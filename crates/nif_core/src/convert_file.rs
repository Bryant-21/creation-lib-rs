use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use indexmap::IndexMap;
use thiserror::Error;

use crate::fo76_collision::{
    CollisionRoute, ExtractedCollisionBody, FO4_CLUTTER_LAYER, FO4_STATIC_LAYER,
    PlannedCollisionBody, RouteCounts, SourceBodyMetadata, SourceCollisionContext,
    classify_source_body, collision_summary_is_invalid, is_dynamic_from_nif_signals,
    motion_type_label, nif_vertices_to_havok, summary_has_degenerate_collision_shape,
};
use crate::model::{NifBlock, NifFile, NifValue, RawVertexLayout, value_f64};
use havok_native::collision::multi_body::{
    BodyMeta, BodyMotionType, build_fo4_multi_body_collision_with_constraints,
};
use havok_native::collision::{
    BuildOptions, CompoundChildKind, GraftCinfo, GraftedConstraints, MultiBodyShape,
    convert_fo76_embedded_static_collision_direct, with_collision_diagnostic_context,
};

const VF_VERTEX: i64 = 0x0001;
const VF_UVS: i64 = 0x0002;
const VF_NORMALS: i64 = 0x0008;
const VF_TANGENTS: i64 = 0x0010;
const VF_VERTEX_COLORS: i64 = 0x0020;
const VF_SKINNED: i64 = 0x0040;
const SLSF1_SPECULAR: u64 = 1 << 0;
const SLSF1_SKINNED: u64 = 1 << 1;
const SLSF1_VERTEX_ALPHA: u64 = 1 << 3;
const SLSF1_USE_FALLOFF: u64 = 1 << 6;
const SLSF1_ENVIRONMENT_MAPPING: u64 = 1 << 7;
const SLSF1_CAST_SHADOWS: u64 = 1 << 9;
const SLSF1_HAIR: u64 = 1 << 18;
const SLSF1_SCREENDOOR_ALPHA_FADE: u64 = 1 << 19;
const SLSF1_OWN_EMIT: u64 = 1 << 22;
const SLSF1_EXTERNAL_EMITTANCE: u64 = 1 << 29;
const SLSF1_DECAL: u64 = 1 << 26;
const SLSF1_DYNAMIC_DECAL: u64 = 1 << 27;
const SLSF1_SOFT_EFFECT: u64 = 1 << 30;
const SLSF1_ZBUFFER_TEST: u64 = 1 << 31;
const SLSF2_TRANSFORM_CHANGED: u64 = 1 << 7;

const FO4_HAIR_PALETTE: &str = r"textures\Actors\Character\Hair\HairColor_LGrad_d.dds";
/// Vanilla FO4 baked-hair NiAlphaProperty: AlphaBlend+AlphaTest, threshold 90
/// for Glow Shader hair and 162 for Default-shader hair.
const FO4_HAIR_ALPHA_FLAGS: u64 = 4844;
const FO4_HAIR_ALPHA_THRESHOLD: u64 = 90;
const FO4_DEFAULT_HAIR_ALPHA_THRESHOLD: u64 = 162;
const SLSF2_ANISOTROPIC_LIGHTING: u64 = 1 << 21;
const BSLSP_SHADER_TYPE_DEFAULT: u64 = 0;
const BSLSP_SHADER_TYPE_ENVIRONMENT_MAP: u64 = 1;
const BSLSP_SHADER_TYPE_GLOW: u64 = 2;
/// The tail only the Environment Map type (1) serializes; another type must not carry it.
const FO4_ENVIRONMENT_MAP_TYPE_FIELDS: [&str; 4] =
    ["Environment Map Scale", "Use Screen Space Reflections", "Wetness Control", "Wetness Control: Use SSR"];
const BSLSP_SHADER_TYPE_SKIN_TINT: u64 = 5;
const BSLSP_SHADER_TYPE_HAIR_TINT: u64 = 6;
const TEX_CLAMP_MODE_CLAMP_S_CLAMP_T: u64 = 0;
const SLSF2_ZBUFFER_WRITE: u32 = 1 << 0;
const SLSF2_DOUBLE_SIDED: u32 = 1 << 4;
const SLSF2_VERTEX_COLORS: u32 = 1 << 5;
const SLSF2_GLOW_MAP: u64 = 1 << 6;
const SLSF2_TREE_ANIM: u32 = 1 << 29;
const SLSF2_EFFECT_LIGHTING: u64 = 1 << 30;
const FO4_PARTICLE_VERTEX_DESC: u64 = 594_510_335_218_548_785;
const FO4_LEGACY_PP_SHADER_FLAGS_1_MASK: u64 = (1 << 0)
    | (1 << 1)
    | (1 << 3)
    | (1 << 7)
    | (1 << 10)
    | (1 << 13)
    | (1 << 15)
    | (1 << 16)
    | (1 << 17)
    | (1 << 18)
    | (1 << 20)
    | (1 << 24)
    | (1 << 26)
    | (1 << 27)
    | (1 << 29)
    | (1 << 31);
// No_LOD_Land_Blend (1 << 14) stays out: FO4 ships no such shader with a glow map, alpha test, skin or reflection, and
// never draws a shape that asks for one.
const FO4_LEGACY_PP_SHADER_FLAGS_2_MASK: u64 = (1 << 0)
    | (1 << 1)
    | (1 << 2)
    | (1 << 3)
    | (1 << 5)
    | (1 << 10)
    | (1 << 11)
    | (1 << 12)
    | (1 << 13)
    | (1 << 16)
    | (1 << 19);
const FO4_TALL_GRASS_SHADER_FLAGS_1: u64 = SLSF1_SPECULAR
    | SLSF1_VERTEX_ALPHA
    | SLSF1_CAST_SHADOWS
    | SLSF1_SCREENDOOR_ALPHA_FADE
    | SLSF1_OWN_EMIT
    | SLSF1_ZBUFFER_TEST;
const FO4_TALL_GRASS_SHADER_FLAGS_2: u64 =
    (SLSF2_ZBUFFER_WRITE | SLSF2_DOUBLE_SIDED | SLSF2_VERTEX_COLORS | SLSF2_TREE_ANIM) as u64;
const BSX_DYNAMIC_FLAG: u64 = 0x40;
const BSX_COMPLEX_FLAG: u64 = 0x08;
const BSX_ARTICULATED_FLAG: u64 = 0x80;
const BSX_ANIMATED_FLAG: u64 = 0x01;
const BSX_RAGDOLL_FLAG: u64 = 0x04;
const BSX_ADDON_FLAG: u64 = 0x10;
const BSX_EDITOR_MARKER_FLAG: u64 = 0x20;
const BSX_EXTERNAL_EMIT_FLAG: u64 = 0x200;
const FO4_TEXTURE_SLOT_COUNT: usize = 10;
const HAVOK_SCALE: f32 = 69.99125;
const LEGACY_HAVOK_SCALE: f32 = 10.0;
/// Gamebryo-era (FO3/FNV) Havok units per FO4 Havok unit. Matches pynifly's `game_collision_sf["FONV"]`.
const LEGACY_HAVOK_UNIT_SCALE: f32 = 1.0 / LEGACY_HAVOK_SCALE;
const DEFAULT_COLLISION_RADIUS: f64 = 0.01;
const FO76_PBR_SHADER_FLAG_CRC: u64 = 731263983;
const FO76_NO_EXPOSURE_SHADER_FLAG_CRC: u64 = 3707406987;
const FO76_TEMP_GROUND_DECAL_MATERIAL: &str =
    "materials\\landscape\\ground\\temp_groundtexture01decal.bgsm";
const FO4_DIRT_PATH_MATERIAL: &str = "Materials\\Landscape\\Ground\\DirtPath01.bgsm";
const FO76_VISIBLE_AABB_FALLBACK_MAX_EXTENT: f32 = 256.0;
const FO76_VISIBLE_AABB_FALLBACK_MIN_EXTENT: f32 = 1.0;
const FO4_NINODE_ROOT_FLAGS: u64 = 0x000E;
const FO76_STATIC_ROOT_FLAG: u64 = 0x4000;
const NIF_NODE_EDITOR_MARKER_FLAG: u64 = 0x2000_0000;
const NIF_NODE_PRESERVE_HIGH_FLAG_COMPANION: u64 = 0x0008_0000;
const FO4_WATER_SHADER_FLAGS_1: u64 = 0x8000_0000;
const FO4_WATER_SHADER_FLAGS_2: u64 = 0x0000_0001;
const FO4_WATER_SHADER_FLAGS: u64 = 0x0000_00C4;

#[derive(Debug, Clone)]
pub struct ConvertFileOptions {
    pub asset_prefix: Option<String>,
    pub material_namespace: Option<String>,
    pub asset_namespace_paths: HashSet<String>,
    pub material_namespace_paths: HashSet<String>,
    pub addon_index_map: HashMap<i64, i64>,
    pub translation_maps_dir: Option<PathBuf>,
    pub skin_policy: crate::skin::LegacySkinPolicy,
    /// Target-game skeleton the translated skin binds to (FO4's shared humanoid `skeleton.nif`), set for `TranslateSkeleton`:
    /// renaming bones alone leaves the source bind matrices, so binds are recomputed against this rest pose.
    /// `PreserveSourceRig` (creatures) ignores it.
    pub target_skeleton: Option<PathBuf>,
    pub auto_skin_reference_body: Option<PathBuf>,
    pub emit_first_person: bool,
    pub first_person_reference: Option<PathBuf>,
    pub morph_weight_cap: f32,
    pub weapon_role: Option<String>,
    pub strip_cloth: bool,
    /// FO76 primary world-model ownership; `None` for a standalone NIF, which has no record context.
    pub movable_world_model: Option<bool>,
    pub oblivion_ground_model: bool,
    /// FNV/FO3 model worn in a head slot: one without a skin is fitted to the head and weighted to it, and its
    /// head-only shapes are fitted over the converted heads.
    pub rigid_headgear: bool,
    /// Worn only by children: head gear takes the child head's frame, and the outfit is fitted to FO4's child body and head.
    pub child_model: bool,
    pub female_model: bool,
    /// FNV/FO3 power armor onto FO4's frame: `target_skeleton` is the power armor skeleton, the
    /// model is widened to clear `frame.nif` beside it and cut down to this piece.
    pub power_armor_piece: Option<crate::skin_retarget::PowerArmorPiece>,
    /// Source-game data root. When set, the FO76->FO4 external-material normalizers read each referenced source BGSM/BGEM to
    /// restore FO4 shader flags and texture fallbacks.
    pub source_material_dir: Option<PathBuf>,
    /// Source material substitutions keyed by canonical `materials/...` paths: the NIF keeps the original material reference
    /// but reads shader texture data from the replacement.
    pub material_source_overrides: HashMap<String, String>,
    /// FO76→FO4 only: F4FS loads the FO76 BGSM/BGEM files and textures, so the shaders keep FO76's material data, texture
    /// names and the `_r`/`_l` maps (FO4 slots 9 and 8).
    pub keep_fo76_materials: bool,
    pub keep_starfield_materials: bool,
    pub cloth_companions: Vec<PathBuf>,
    pub starfield_animation: Option<crate::sf_anim::SfAnimationSource>,
    pub starfield_weapon_animation: Option<String>,
    pub reference_nifs: Arc<ReferenceNifs>,
    pub material_swaps: Vec<crate::material_swaps::MaterialSwap>,
    pub capture_source_texture_refs: bool,
    /// Skyrim skin textures (lowercase, `textures/`-relative) → the FO4 texture-set path of their tangent-space or
    /// tone-matched version. A skin shape whose normal map is here keeps FO4's Skin Tint.
    pub skyrim_skin_textures: Arc<HashMap<String, String>>,
}

impl Default for ConvertFileOptions {
    fn default() -> Self {
        Self {
            asset_prefix: None,
            material_namespace: None,
            asset_namespace_paths: HashSet::new(),
            material_namespace_paths: HashSet::new(),
            addon_index_map: HashMap::new(),
            translation_maps_dir: None,
            skin_policy: crate::skin::LegacySkinPolicy::default(),
            target_skeleton: None,
            auto_skin_reference_body: None,
            emit_first_person: false,
            first_person_reference: None,
            morph_weight_cap: 0.5,
            weapon_role: None,
            strip_cloth: false,
            movable_world_model: None,
            oblivion_ground_model: false,
            rigid_headgear: false,
            child_model: false,
            female_model: false,
            power_armor_piece: None,
            source_material_dir: None,
            material_source_overrides: HashMap::new(),
            keep_fo76_materials: false,
            keep_starfield_materials: false,
            cloth_companions: Vec::new(),
            starfield_animation: None,
            starfield_weapon_animation: None,
            reference_nifs: Default::default(),
            material_swaps: Vec::new(),
            capture_source_texture_refs: false,
            skyrim_skin_textures: Default::default(),
        }
    }
}

/// Target-game meshes the skin rebind reads, parsed once per options value and its clones.
#[derive(Default)]
pub struct ReferenceNifs {
    loaded: Mutex<HashMap<PathBuf, Arc<OnceLock<Result<Arc<NifFile>, String>>>>>,
    skin: Mutex<HashMap<(PathBuf, bool, bool, bool), Arc<OnceLock<crate::skin_retarget::SkinReference>>>>,
}

impl std::fmt::Debug for ReferenceNifs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReferenceNifs")
    }
}

impl ReferenceNifs {
    pub fn load(&self, path: &Path) -> Result<Arc<NifFile>, String> {
        let cell = self
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(path.to_path_buf())
            .or_default()
            .clone();
        cell.get_or_init(|| NifFile::load(path.to_path_buf()).map(Arc::new).map_err(|error| error.to_string())).clone()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ConvertFileReport {
    pub supported: bool,
    pub changes: Vec<String>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    pub emitted_bgsms: Vec<String>,
    pub emitted_textures: Vec<String>,
    pub emitted_behaviors: Vec<String>,
    pub emitted_first_person: Option<String>,
    pub rigid_shield: bool,
    pub final_dependencies: Option<FinalNifDependencies>,
    pub source_texture_refs: Option<Vec<String>>,
    pub shapes_skinned: usize,
    pub vertices_repacked: usize,
    pub bones_remapped: usize,
    pub bones_dropped_unmapped: usize,
    pub weights_redistributed: usize,
    pub vertices_morph_weighted: usize,
    /// Legacy source collision had stairs (a Havok stairs material or a stepped flight).
    pub legacy_source_stairs: bool,
    /// ...and the rebuilt FO4 collision gives characters no way to climb them.
    pub legacy_stairs_missing: bool,
    /// The collision rebuilt from legacy source shapes spans over twice the visible mesh.
    pub legacy_collision_oversized: bool,
    /// Fractional: most steps of most NIFs run under a millisecond.
    pub timings_ms: Vec<(String, f64)>,
    /// Textures the output names that the caller must bake: a Gamebryo base layer times its dark map.
    pub dark_bakes: Vec<DarkBake>,
}

/// `texture` = `base` RGB times `dark` RGB with `base`'s alpha (Gamebryo's dark stage). NIF texture paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DarkBake {
    pub texture: String,
    pub base: String,
    pub dark: String,
}

#[derive(Debug, Clone)]
pub struct FinalNifDependencies {
    pub digest: [u8; 32],
    pub materials: Vec<String>,
}

impl FinalNifDependencies {
    pub fn capture(nif: &NifFile, bytes: &[u8]) -> Self {
        Self {
            digest: *blake3::hash(bytes).as_bytes(),
            materials: nif.referenced_asset_paths().materials,
        }
    }
}

#[derive(Debug)]
struct PlannedTextureEmission {
    target_path: PathBuf,
    target_relative_path: String,
    bytes: fn() -> Vec<u8>,
}

/// Called with a step's name when it ends; `examples/nif_heap_probe.rs` reads the allocator's peak here.
pub static STEP_OBSERVER: std::sync::OnceLock<fn(&str)> = std::sync::OnceLock::new();

impl ConvertFileReport {
    fn record_timing_ms(&mut self, step: &str, started: Instant) {
        self.timings_ms.push((step.to_string(), started.elapsed().as_secs_f64() * 1000.0));
        if let Some(observe) = STEP_OBSERVER.get() {
            observe(step);
        }
    }
}

#[derive(Debug, Error)]
pub enum ConvertFileError {
    #[error("read: {0}")]
    Read(#[from] crate::io::ReadError),
    #[error("write: {0}")]
    Write(#[from] crate::io::WriteError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("legacy skin conversion: {0}")]
    LegacySkin(#[from] crate::skin::ConvertLegacySkinError),
    #[error("preserve-source-rig conversion rejected {path}: {reason}")]
    PreserveSourceRig { path: PathBuf, reason: String },
    #[error("invalid source-rig target-relative path {path:?}: {reason}")]
    InvalidSourceRigTargetPath { path: String, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceRigNifKind {
    Body,
    Skeleton,
    BodyPartReplacement,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceRigNifOutputProvenance {
    PreserveSourceRigConversion,
}

#[derive(Debug, Clone)]
pub struct SourceRigNifStageReceipt {
    pub kind: SourceRigNifKind,
    pub output_provenance: SourceRigNifOutputProvenance,
    pub source_path: PathBuf,
    pub staged_target_path: PathBuf,
    pub target_relative_path: String,
    pub output_len: u64,
    pub output_fingerprint: u64,
    pub report: ConvertFileReport,
}

pub fn stage_preserve_source_rig_nif(
    kind: SourceRigNifKind,
    source_path: &Path,
    staged_target_path: &Path,
    target_relative_path: &str,
    source_game: &str,
    bgsm_output_dir: Option<&Path>,
    base_options: &ConvertFileOptions,
) -> Result<SourceRigNifStageReceipt, ConvertFileError> {
    let target_relative_path = normalize_source_rig_target_path(target_relative_path)?;
    let mut options = base_options.clone();
    options.skin_policy = crate::skin::LegacySkinPolicy::PreserveSourceRig;
    let report = convert_nif_file_impl(
        source_path,
        staged_target_path,
        source_game,
        "fo4",
        bgsm_output_dir,
        &options,
        kind == SourceRigNifKind::BodyPartReplacement,
        None,
        None,
    )?;
    if !report.supported {
        return Err(ConvertFileError::PreserveSourceRig {
            path: source_path.to_path_buf(),
            reason: if report.errors.is_empty() {
                "conversion did not produce a supported FO4 NIF".to_string()
            } else {
                report.errors.join("; ")
            },
        });
    }
    let output = source_vfs::read(staged_target_path)?;
    Ok(SourceRigNifStageReceipt {
        kind,
        output_provenance: SourceRigNifOutputProvenance::PreserveSourceRigConversion,
        source_path: source_path.to_path_buf(),
        staged_target_path: staged_target_path.to_path_buf(),
        target_relative_path,
        output_len: output.len() as u64,
        output_fingerprint: output.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3)
        }),
        report,
    })
}

fn normalize_source_rig_target_path(path: &str) -> Result<String, ConvertFileError> {
    if Path::new(path).is_absolute()
        || path.trim_start().starts_with('/')
        || path.trim_start().starts_with('\\')
    {
        return Err(ConvertFileError::InvalidSourceRigTargetPath {
            path: path.to_string(),
            reason: "path must stay relative to the staging root".to_string(),
        });
    }
    let mut parts = Vec::new();
    for part in path.trim().replace('\\', "/").split('/') {
        let part = part.trim();
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(':') {
            return Err(ConvertFileError::InvalidSourceRigTargetPath {
                path: path.to_string(),
                reason: "path must stay relative to the staging root".to_string(),
            });
        }
        parts.push(part.to_ascii_lowercase());
    }
    if parts.is_empty() {
        return Err(ConvertFileError::InvalidSourceRigTargetPath {
            path: path.to_string(),
            reason: "path is empty".to_string(),
        });
    }
    Ok(parts.join("/"))
}

pub fn load_skyrim_material_source_nif(
    source_path: &Path,
) -> Result<NifFile, crate::io::ReadError> {
    skyrim_material_source_nif(source_path, NifFile::load(source_path.to_path_buf())?)
}

pub fn skyrim_material_source_nif(
    source_path: &Path,
    mut source: NifFile,
) -> Result<NifFile, crate::io::ReadError> {
    if crate::skyrim::validate_unskinned_geometry(&source).is_err() {
        if let Some((fallback, _)) = crate::skyrim::load_static_tree_fallback(source_path, &source)? {
            return Ok(fallback);
        }
        // Mirror the converter: the bake renumbers blocks, and sidecars are named by the baked shader ids.
        if source.blocks.iter().any(|block| block.type_name == "BSTreeNode") {
            let mut baked = source.clone();
            if crate::skyrim::bake_rest_pose_tree_skin(&mut baked).is_ok() {
                source = baked;
            }
        }
    }
    Ok(source)
}

pub fn convert_nif_file(
    src: &Path,
    dst: &Path,
    source_game: &str,
    target_game: &str,
    bgsm_output_dir: Option<&Path>,
    options: &ConvertFileOptions,
) -> Result<ConvertFileReport, ConvertFileError> {
    convert_nif_file_impl(
        src,
        dst,
        source_game,
        target_game,
        bgsm_output_dir,
        options,
        false,
        None,
        None,
    )
}

/// Leaves final serialization, dependency capture and first-person siblings to the material pass.
pub fn convert_nif_file_for_materials(
    src: &Path,
    dst: &Path,
    source_game: &str,
    target_game: &str,
    options: &ConvertFileOptions,
) -> Result<(ConvertFileReport, Option<NifFile>), ConvertFileError> {
    let mut converted = None;
    let report = convert_nif_file_impl(src, dst, source_game, target_game, None, options, false, Some(&mut converted), None)?;
    if converted.is_none() && report.supported && report.errors.is_empty() {
        converted = Some(NifFile::load(dst.to_path_buf())?);
    }
    Ok((report, converted))
}

pub struct Fo76MeshInput<'a> {
    source: &'a Path,
    mesh: NifFile,
    load_time: std::time::Duration,
}

impl<'a> Fo76MeshInput<'a> {
    pub fn read(path: &'a Path) -> Result<Option<Self>, ConvertFileError> {
        let started = Instant::now();
        let bytes = source_vfs::read(path)?;
        if !recognized_nif_header(&bytes) {
            return Ok(None);
        }
        let mesh = NifFile::from_bytes_for_header_retarget(&bytes, path.to_path_buf(), "fo4")?;
        Ok(Some(Self { source: path, mesh, load_time: started.elapsed() }))
    }

    pub fn references(&self) -> crate::model::ReferencedAssetPaths {
        self.mesh.referenced_asset_paths()
    }

    pub fn convert(
        self, dst: &Path, bgsm_output_dir: Option<&Path>, options: &ConvertFileOptions,
    ) -> Result<ConvertFileReport, ConvertFileError> {
        convert_nif_file_impl(self.source, dst, "fo76", "fo4", bgsm_output_dir, options, false, None, Some(self))
    }
}

fn convert_nif_file_impl(
    src: &Path,
    dst: &Path,
    source_game: &str,
    target_game: &str,
    bgsm_output_dir: Option<&Path>,
    options: &ConvertFileOptions,
    embedded_source_rig_collision: bool,
    converted: Option<&mut Option<NifFile>>,
    fo76_input: Option<Fo76MeshInput<'_>>,
) -> Result<ConvertFileReport, ConvertFileError> {
    let prepared_load = fo76_input.as_ref().map(|input| input.load_time).unwrap_or_default();
    let total_started = Instant::now() - prepared_load;
    let source_game = normalize_game(source_game);
    let target_game = normalize_game(target_game);
    let weapon_role = options
        .weapon_role
        .as_deref()
        .map(normalize_weapon_role)
        .filter(|role| matches!(*role, "gun" | "melee"));

    let mut report = ConvertFileReport::default();
    if source_game == target_game
        && options.addon_index_map.is_empty()
        && weapon_role.is_none()
        && !options.emit_first_person
    {
        let copy_started = Instant::now();
        copy_file(src, dst)?;
        report.record_timing_ms("copy_file", copy_started);
        report.supported = true;
        report
            .changes
            .push("Copied NIF without retargeting".to_string());
        report.record_timing_ms("total", total_started);
        return Ok(report);
    }

    if source_game != target_game
        && !matches!(
            (source_game.as_str(), target_game.as_str()),
            ("fnv", "fo4")
                | ("oblivion", "fo4")
                | ("fo3", "fo4")
                | ("fo76", "fo4")
                | ("skyrimse", "fo4")
                | ("starfield", "fo4")
        )
    {
        report.errors.push(format!(
            "native NIF conversion does not support {source_game} -> {target_game}"
        ));
        report.record_timing_ms("total", total_started);
        return Ok(report);
    }

    let preflight_started = Instant::now();
    if fo76_input.is_none() && !has_nif_header(src)? {
        report.record_timing_ms("preflight", preflight_started);
        report
            .errors
            .push("source is not a recognized NIF file".to_string());
        report.record_timing_ms("total", total_started);
        return Ok(report);
    }
    report.record_timing_ms("preflight", preflight_started);

    if source_game == "starfield" && target_game == "fo4" {
        let sf_started = Instant::now();
        let material_namespace = options.material_namespace.clone();
        let material_namespace_paths = options
            .material_namespace_paths
            .iter()
            .flat_map(|path| {
                if !options.keep_starfield_materials && path.to_ascii_lowercase().ends_with(".mat")
                {
                    let stem = &path[..path.len() - 4];
                    vec![format!("{stem}.bgsm"), format!("{stem}.bgem")]
                } else {
                    vec![path.clone()]
                }
            })
            .collect::<std::collections::HashSet<_>>();
        let keep_materials = options.keep_starfield_materials;
        let materials_db = options
            .source_material_dir
            .as_deref()
            .map(|root| root.join("Materials/materialsbeta.cdb"))
            .filter(|path| source_vfs::is_file(&path));
        let sf_opts = crate::sf_convert::SfConvertOptions {
            geometries_root: crate::sf_convert::default_geometries_root(src),
            material_path_rewriter: Some(Box::new(move |path| {
                let path = if keep_materials || !path.to_ascii_lowercase().ends_with(".mat") {
                    path.to_owned()
                } else {
                    let effect = materials_db.as_deref().is_some_and(|db| {
                        materials_native::cdb_to_bgsm::starfield_material_is_effect(db, path)
                    });
                    materials_native::sf_mat_bake::output_material_path(path, effect)
                };
                namespace_external_material_path(
                    &path,
                    material_namespace.as_deref(),
                    &material_namespace_paths,
                )
            })),
            target_skeleton: options.target_skeleton.clone(),
            translation_maps_dir: options.translation_maps_dir.clone(),
            weapon_role: options.weapon_role.clone(),
            cloth_companions: options.cloth_companions.clone(),
            animation: options.starfield_animation.clone(),
            weapon_animation: options.starfield_weapon_animation.clone(),
        };
        match crate::sf_convert::convert_starfield_nif(src, dst, &sf_opts) {
            Ok(sf_report) => {
                report.supported = true;
                report.changes.push(format!(
                    "Starfield BSGeometry -> FO4 BSTriShape: {} shape(s); collision decoded={} fallback={} none={}",
                    sf_report.shapes,
                    sf_report.collision_decoded,
                    sf_report.collision_fallback,
                    sf_report.collision_none
                ));
                if sf_report.skinned_shapes > 0 {
                    report.changes.push(format!(
                        "Starfield skin retarget: {} shape(s), {} vertices reduced to four merged influences, maximum discarded weight {:.6}",
                        sf_report.skinned_shapes, sf_report.reduced_skin_vertices,
                        sf_report.max_discarded_skin_weight,
                    ));
                }
                if !sf_report.skin_rigs.is_empty() {
                    let max_move = sf_report.skin_fit.values().map(|(_, _, max)| *max).fold(0.0, f64::max);
                    report.changes.push(format!(
                        "Starfield apparel onto the FO4 human skeleton: rigs {:?}, largest move {max_move:.1} cm, rig-less bones {:?}",
                        sf_report.skin_rigs, sf_report.rigless_skin_bones,
                    ));
                }
                if sf_report.sequences > 0 {
                    report.changes.push(format!(
                        "Starfield animation graph -> FO4 controllers: {} sequence(s) on {} node(s)",
                        sf_report.sequences, sf_report.animated_nodes,
                    ));
                }
                if !sf_report.cloth_dropped.is_empty() {
                    report.warnings.push(format!(
                        "Starfield cloth not simulated in FO4, mesh converted as a static skin: {}",
                        sf_report.cloth_dropped.join("; ")
                    ));
                }
                if !sf_report.off_skeleton_shapes.is_empty() {
                    report.warnings.push(format!(
                        "Starfield worn shape(s) not skinned to the FO4 skeleton, drawn at the actor's root: {}",
                        sf_report.off_skeleton_shapes.join(", ")
                    ));
                }
                if !sf_report.missing_materials.is_empty() {
                    report.warnings.push(format!(
                        "Starfield material(s) missing from the output, the shapes draw untextured: {}",
                        sf_report.missing_materials.join(", ")
                    ));
                }
                if let Some(reason) = &sf_report.animation_skipped {
                    report.changes.push(format!("Starfield animation graph not applied: {reason}"));
                }
                if sf_report.cloth_blobs > 0 {
                    report.changes.push(format!(
                        "Starfield cloth retarget: {} validated blob(s), {} custom simulation bone(s), {} unused unbound transform(s)",
                        sf_report.cloth_blobs, sf_report.custom_cloth_bones, sf_report.unbound_cloth_bones,
                    ));
                }
            }
            Err(error) => report.errors.push(error),
        }
        report.record_timing_ms("sf_convert", sf_started);
        report.record_timing_ms("total", total_started);
        return Ok(report);
    }

    let load_started = Instant::now() - prepared_load;
    let mut nif = if let Some(input) = fo76_input {
        input.mesh
    } else if source_game == "fo76" && target_game == "fo4" {
        NifFile::load_for_header_retarget(src.to_path_buf(), &target_game)?
    } else {
        NifFile::load(src.to_path_buf())?
    };
    if options.capture_source_texture_refs {
        report.source_texture_refs = Some(nif.referenced_asset_paths().textures);
    }
    nif.upgrade_netimmerse_fields();
    if let Err(error) = nif.resolve_sequence_palettes() {
        report.errors.push(error);
        return Ok(report);
    }
    nif.move_manager_controlled_into_flags();
    report.record_timing_ms("load", load_started);
    // From the source, before any pass drops or adds shapes: the 3D index counts the source's geometry.
    let swap_targets = crate::material_swaps::swap_targets(&nif, &options.material_swaps);
    if source_game == "skyrimse" && target_game == "fo4" && crate::tes_shield::is_shield(&nif)
        && nif.blocks.iter().any(|block| matches!(block.type_name.as_str(), "NiSkinInstance" | "BSDismemberSkinInstance")) {
        report.errors.push("TES shield conversion currently supports rigid attachments only".into());
        return Ok(report);
    }
    let oblivion_legacy = source_game == "oblivion" && target_game == "fo4";
    if oblivion_legacy && options.oblivion_ground_model {
        // Shared worn/ground meshes keep their original local geometry and collision when dropped.
        let ids: Vec<_> = nif.blocks.iter().filter(|b|
            matches!(b.type_name.as_str(), "NiSkinInstance" | "BSDismemberSkinInstance" | "NiSkinData" | "NiSkinPartition")
            || b.type_name == "NiStringExtraData" && b.get_field("Name") == Some(&NifValue::String("Prn".into()))
        ).map(|b| b.block_id).collect();
        nif.remove_blocks(&ids);
    }
    if oblivion_legacy && options.skin_policy == crate::skin::LegacySkinPolicy::TranslateSkeleton
        && crate::tes_shield::rigid_wearable_parent(&nif).is_some() {
        let Some(source_root) = asset_data_root(src, "meshes").filter(|_| options.translation_maps_dir.is_some() && options.target_skeleton.is_some()) else {
            report.errors.push("Rigid Oblivion wearable requires an extracted Meshes root, skeleton translation map and target skeleton".into());
            return Ok(report);
        };
        let skeleton = NifFile::load(source_root.join("meshes/characters/_male/skeleton.nif"))?;
        if let Err(error) = crate::tes_shield::skin_oblivion_attachment(&mut nif, &skeleton) {
            report.errors.push(error);
            return Ok(report);
        }
        report.changes.push("Skinned rigid Oblivion wearable to its source attachment bone".into());
    }
    if options.rigid_headgear && matches!(source_game.as_str(), "fnv" | "fo3") && target_game == "fo4"
        && options.skin_policy == crate::skin::LegacySkinPolicy::TranslateSkeleton && crate::tes_shield::has_no_skin(&nif) {
        if let Err(error) = crate::tes_shield::skin_legacy_headgear(&mut nif) {
            report.errors.push(error);
            return Ok(report);
        }
        report.changes.push("Skinned rigid FNV/FO3 headgear to the head".into());
    }
    if source_game == "skyrimse" && target_game == "fo4" && bgsm_output_dir.is_some() {
        // Before the held-object collision strip renumbers the shaders.
        crate::skyrim::tag_source_shader_ids(&mut nif);
    }
    let held_object = target_game == "fo4" && crate::tes_shield::hang_held_object(&mut nif, src, &source_game);
    if held_object {
        report.changes.push("Hung the anim object on FO4's skeleton".into());
    }
    if matches!(source_game.as_str(), "fnv" | "fo3") && target_game == "fo4" && crate::tes_shield::bake_rigid_attachment_root(&mut nif) {
        report.changes.push("Moved the Prn part's root transform onto a child basis node".into());
    }
    let source_game = if oblivion_legacy {
        let mesh_dir = crate::tes_shield::oblivion_mesh_dir(src);
        match crate::tes_shield::prepare_oblivion(&mut nif, options.skin_policy == crate::skin::LegacySkinPolicy::PreserveSourceRig, mesh_dir.as_deref()) {
            Ok(bakes) => report.dark_bakes = bakes,
            Err(error) => {
                report.errors.push(error);
                return Ok(report);
            }
        }
        "fnv".to_owned()
    } else { source_game };
    if let Some((block, reason)) = nif.blocks.iter().find_map(|block| {
        crate::operations::access::index_sensitive_geometry_reason(&nif, block)
            .map(|reason| (block.block_id, reason))
    }) {
        report.errors.push(format!("shape {block}: cannot retarget or postprocess: {reason}"));
        report.record_timing_ms("total", total_started);
        return Ok(report);
    }
    let required_legacy_glow_textures =
        required_legacy_glow_texture_paths(&nif, &source_game, &target_game);
    let mut planned_texture_emissions = Vec::new();
    let skyrim_to_fo4 = source_game == "skyrimse" && target_game == "fo4";
    let source_weapon_options = skyrim_to_fo4
        .then(|| crate::skyrim_weapon::source_rig_options(&mut nif, options))
        .flatten();
    let options = source_weapon_options.as_ref().unwrap_or(options);
    if source_weapon_options.is_some() {
        report
            .changes
            .push("Preserved Skyrim bow/crossbow local rig and attached it to FO4 WEAPON".into());
    }
    let defer_legacy_source_rig_ragdoll = !embedded_source_rig_collision
        && should_defer_legacy_source_rig_ragdoll(
            &nif,
            if oblivion_legacy { "oblivion" } else { &source_game },
            &target_game,
            options.skin_policy,
        );
    if skyrim_to_fo4
        && nif
            .blocks
            .iter()
            .any(|block| block.type_name == "BSTreeNode")
    {
        if let Err(error) = crate::skyrim::validate_unskinned_geometry(&nif) {
            match crate::skyrim::load_static_tree_fallback(src, &nif)? {
                Some((fallback, fallback_path)) => {
                    nif = fallback;
                    report.changes.push(format!(
                        "Skyrim tree skinning: used static switch child {}",
                        fallback_path.display()
                    ));
                }
                None => match crate::skyrim::bake_rest_pose_tree_skin(&mut nif) {
                    Ok(baked) => report.changes.push(format!(
                        "Skyrim tree skinning: baked {baked} skinned shape(s) to static rest-pose geometry"
                    )),
                    Err(reason) => {
                        report.errors.push(format!("{error}; {reason}"));
                        report.record_timing_ms("total", total_started);
                        return Ok(report);
                    }
                },
            }
        }
    }
    if skyrim_to_fo4 {
        if let Err(error) = crate::skyrim::validate_supported_geometry(&nif) {
            if matches!(
                options.skin_policy,
                crate::skin::LegacySkinPolicy::PreserveSourceRig
            ) {
                return Err(ConvertFileError::PreserveSourceRig {
                    path: src.to_path_buf(),
                    reason: error,
                });
            }
            report.errors.push(error);
            report.record_timing_ms("total", total_started);
            return Ok(report);
        }
        if crate::skyrim::contains_skinned_geometry(&nif)
            && matches!(
                options.skin_policy,
                crate::skin::LegacySkinPolicy::TranslateSkeleton
            )
            && options.translation_maps_dir.is_none()
        {
            report.errors.push(
                "Skyrim skinned NIF conversion requires translation_maps_dir for skeleton remapping"
                    .to_string(),
            );
            report.record_timing_ms("total", total_started);
            return Ok(report);
        }
    }
    if skyrim_to_fo4 && bgsm_output_dir.is_some() && !held_object {
        crate::skyrim::tag_source_shader_ids(&mut nif);
    }
    if skyrim_to_fo4
        && matches!(options.skin_policy, crate::skin::LegacySkinPolicy::TranslateSkeleton)
        && let Some(source_root) = options.source_material_dir.as_deref()
    {
        add_skyrim_naked_feet(&mut nif, src, source_root, options.female_model, bgsm_output_dir.is_some(), &mut report);
    }
    if skyrim_to_fo4 || oblivion_legacy {
        let stripped = crate::skyrim_weapon::strip_sheath_and_blood_effects(&mut nif);
        if stripped > 0 {
            report.changes.push(format!("TES melee weapon: removed {stripped} scabbard/blood effect shape(s)"));
        }
    }
    if source_game != target_game {
        let step_started = Instant::now();
        retarget_header(&mut nif, &target_game, &mut report);
        report.record_timing_ms("retarget_header", step_started);
        if skyrim_to_fo4 {
            let step_started = Instant::now();
            run_legacy_skin_conversion(
                &mut nif,
                src,
                if oblivion_legacy { "oblivion" } else { &source_game },
                &target_game,
                options,
                &mut report,
            )?;
            mark_skinned_shape_shaders(&mut nif);
            report.record_timing_ms("skyrim_skin_conversion", step_started);

            let step_started = Instant::now();
            let normalized = crate::skyrim::normalize_static_geometry(&mut nif);
            if normalized > 0 {
                report.changes.push(format!(
                    "Skyrim static geometry: normalized {normalized} shape(s) to the FO4 vertex stream"
                ));
            }
            let emitters = crate::particle_emitters::add_fo4_mesh_emitter_data(&mut nif);
            if emitters > 0 {
                report.changes.push(format!("Particles: FO4 BSPositionData on {emitters} mesh-emitter shape(s)"));
            }
            report.record_timing_ms("skyrim_static_geometry", step_started);

            let step_started = Instant::now();
            normalize_texture_sets(
                &mut nif,
                &source_game,
                &target_game,
                options.asset_prefix.as_deref(),
                &options.asset_namespace_paths,
                &mut report,
            );
            normalize_inline_texture_paths(&mut nif, &source_game, options, &mut report);
            report.record_timing_ms("normalize_texture_sets", step_started);

            let step_started = Instant::now();
            if let Some(output_dir) = bgsm_output_dir {
                let material_report = crate::skyrim::synthesize_fo4_materials(
                    &mut nif,
                    src,
                    output_dir,
                    &options.skyrim_skin_textures,
                    &swap_targets,
                )?;
                report.emitted_bgsms.extend(
                    material_report
                        .emitted
                        .into_iter()
                        .map(|path| path.to_string_lossy().into_owned()),
                );
                report.warnings.extend(material_report.warnings);
                if !report.emitted_bgsms.is_empty() {
                    report.changes.push(format!(
                        "Skyrim inline shaders: emitted {} FO4 BGSM/BGEM material(s)",
                        report.emitted_bgsms.len()
                    ));
                }
            } else if nif.blocks.iter().any(|block| {
                matches!(
                    block.type_name.as_str(),
                    "BSLightingShaderProperty" | "BSEffectShaderProperty"
                )
            }) {
                report.warnings.push(
                    "Skyrim inline shaders require bgsm_output_dir; no external FO4 material was emitted"
                        .to_string(),
                );
            }
            report.record_timing_ms("skyrim_materials", step_started);

            let step_started = Instant::now();
            ensure_fo4_effect_shader_defaults(&mut nif, &mut report);
            ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, true);
            report.record_timing_ms("skyrim_fo4_shader_defaults", step_started);

            let step_started = Instant::now();
            let preserve_source_rig = !embedded_source_rig_collision
                && matches!(
                    options.skin_policy,
                    crate::skin::LegacySkinPolicy::PreserveSourceRig
                );
            let had_active_legacy_collision = !preserve_source_rig
                && matches!(weapon_role, Some("melee"))
                && nif.blocks.iter().any(|block| {
                    block.type_name == "bhkCollisionObject"
                        && value_u64(block.get_field("Flags"))
                            .is_some_and(|flags| flags & 0x01 != 0)
                });
            // Before the collision converts: a Prn the sheath retarget restamps is no shield, and gets no shield basis.
            if crate::skyrim_weapon::retarget_sheath_parent(&mut nif) {
                report.changes.push("Skyrim weapon: sheath parent retargeted to the FO4 Weapon bone".into());
            }
            if !preserve_source_rig && crate::tes_shield::has_attachment(&nif) {
                let (basis, offset) = crate::tes_shield::shield_basis(&nif).unwrap_or(([0.0, 0.0, 0.0, 1.0], [0.0; 3]));
                if !crate::skyrim_collision::seat_body_on_root(&mut nif, basis, offset)
                    && nif.blocks.iter().any(|block| block.type_name.ends_with("CollisionObject"))
                {
                    report.warnings.push("Skyrim attached model: collision body not seated on the root; FO4 may proxy it under an actor".into());
                }
            }
            let collision_report = if preserve_source_rig {
                strip_source_rig_collision(&mut nif)
            } else {
                let ragdoll = crate::skyrim_collision::bridge_skeleton_ragdoll(&mut nif);
                if ragdoll.converted > 0 {
                    report.changes.push(format!(
                        "Skyrim skeleton ragdoll: {} bodies -> FO4 bhkRagdollSystem",
                        ragdoll.converted
                    ));
                }
                let assemblies = crate::skyrim_collision::bridge_constrained_assemblies(&mut nif, 1.0, false);
                if assemblies.converted > 0 {
                    report.changes.push(format!(
                        "Skyrim constrained assembly: {} bodies -> FO4 bhkPhysicsSystem with constraints",
                        assemblies.converted
                    ));
                }
                let mut collision = crate::skyrim_collision::bridge_static_collision(&mut nif);
                collision.stripped += ragdoll.stripped;
                collision.warnings.extend(ragdoll.warnings);
                collision.warnings.extend(assemblies.warnings);
                collision
            };
            if collision_report.converted > 0 || collision_report.stripped > 0 {
                report.changes.push(format!(
                    "Skyrim static collision: converted {} chain(s), stripped {} unsupported chain(s)",
                    collision_report.converted, collision_report.stripped
                ));
            }
            if had_active_legacy_collision && collision_report.stripped > 0 {
                report.warnings.push(
                    "Skyrim melee weapon active collision is not FO4-compatible and was stripped; the Havok BSX flag will be cleared when no converted collision remains"
                        .to_string(),
                );
            }
            report.warnings.extend(collision_report.warnings);
            drop_skyrim_blocks_without_fo4_equivalent(&mut nif, &mut report);
            report.record_timing_ms("skyrim_static_collision", step_started);
        } else if source_game == "fo76" && target_game == "fo4" {
            let step_started = Instant::now();
            prepare_fo76_nuke_sequences(&mut nif, src, &mut report);
            report.record_timing_ms("fo76_nuke_sequences", step_started);
            let step_started = Instant::now();
            repair_fo76_held_prop_transform(&mut nif, src, &mut report);
            report.record_timing_ms("fo76_held_prop_transform", step_started);
            let step_started = Instant::now();
            fix_fo76_float_controllers(&mut nif, &mut report);
            clamp_fo76_negative_emissive_keys(&mut nif, &mut report);
            report.record_timing_ms("fo76_float_controllers", step_started);
            let step_started = Instant::now();
            strip_fo76_rot_dampening_controllers(&mut nif, &mut report);
            report.record_timing_ms("fo76_rot_dampening_controllers", step_started);
            let step_started = Instant::now();
            flatten_fo76_effect_shader(&mut nif, &mut report);
            report.record_timing_ms("fo76_effect_shader", step_started);
            let step_started = Instant::now();
            ensure_fo4_effect_shader_defaults(&mut nif, &mut report);
            report.record_timing_ms("fo4_effect_shader_defaults", step_started);
            let step_started = Instant::now();
            flatten_fo76_water_shader(&mut nif, &mut report);
            report.record_timing_ms("fo76_water_shader", step_started);
            let step_started = Instant::now();
            flatten_fo76_lighting_shader(&mut nif, &mut report);
            report.record_timing_ms("fo76_lighting_shader", step_started);
            let step_started = Instant::now();
            normalize_fo76_nuke_visuals(&mut nif, src, &mut report);
            report.record_timing_ms("fo76_nuke_visuals", step_started);
            let step_started = Instant::now();
            clear_static_shape_skinned_shader_flags(&mut nif, &mut report);
            report.record_timing_ms("fo76_shader_skin_flags", step_started);
            let step_started = Instant::now();
            rewire_orphan_texture_sets(&mut nif, &mut report);
            report.record_timing_ms("fo76_orphan_texture_sets", step_started);
            let step_started = Instant::now();
            propagate_texture_sets_by_material(&mut nif, &mut report);
            report.record_timing_ms("fo76_material_texture_sets", step_started);
            let step_started = Instant::now();
            clear_fo76_shapes_with_broken_vertices(&mut nif, &mut report);
            strip_fo76_position_data(&mut nif, &mut report);
            report.record_timing_ms("fo76_position_data", step_started);
            let step_started = Instant::now();
            ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
            report.record_timing_ms("fo4_lighting_shader_defaults", step_started);
            let step_started = Instant::now();
            if options.keep_fo76_materials {
                keep_fo76_pbr_texture_slots(&mut nif, &mut report);
            } else {
                remap_fo76_texture_slots(&mut nif, &mut report);
            }
            report.record_timing_ms("fo76_texture_slots", step_started);
            if !options.keep_fo76_materials {
                let step_started = Instant::now();
                normalize_external_bgsm_shader_data_with_overrides(
                    &mut nif,
                    options.source_material_dir.as_deref(),
                    &options.material_source_overrides,
                    &mut report,
                );
                report.record_timing_ms("fo4_external_bgsm_shader_data", step_started);
                let step_started = Instant::now();
                normalize_external_bgem_shader_data_with_overrides(
                    &mut nif,
                    options.source_material_dir.as_deref(),
                    &options.material_source_overrides,
                    &mut report,
                );
                report.record_timing_ms("fo4_external_bgem_shader_data", step_started);
            }
            let step_started = Instant::now();
            normalize_fo4_type_gated_shader_flags(&mut nif, &mut report, false);
            report.record_timing_ms("fo4_type_gated_shader_flags", step_started);
            let step_started = Instant::now();
            let static_variant = options.strip_cloth && options.movable_world_model == Some(false);
            rebuild_fo76_np_collision(&mut nif, &mut report, options.movable_world_model, static_variant);
            report.record_timing_ms("fo76_np_collision", step_started);
            let step_started = Instant::now();
            synthesize_fo76_loose_item_collision(&mut nif, &mut report, options.movable_world_model, static_variant);
            if static_variant {
                for block in nif.blocks.iter_mut().filter(|block| block.type_name == "BSXFlags") {
                    let flags = value_u64(block.get_field("Integer Data")).unwrap_or(0);
                    block.set_field("Integer Data", NifValue::UInt(flags & !BSX_DYNAMIC_FLAG));
                }
            }
            report.record_timing_ms("fo76_ground_object_collision", step_started);
            let step_started = Instant::now();
            convert_fo76_havok_blobs(&mut nif, &mut report);
            report.record_timing_ms("fo76_havok_blobs", step_started);
            let step_started = Instant::now();
            strip_fo76_collision_query_proxies(&mut nif, &mut report);
            report.record_timing_ms("fo76_collision_query_proxies", step_started);
            parent_fo76_backpack_layout_to_chest(&mut nif, &mut report);
            let step_started = Instant::now();
            if options.strip_cloth {
                strip_fo76_cloth_blobs(&mut nif, &mut report);
            } else {
                convert_fo76_cloth_blobs(&mut nif, &mut report);
            }
            report.record_timing_ms("fo76_cloth_blobs", step_started);
            let step_started = Instant::now();
            normalize_fo76_headwear_segments(&mut nif, &mut report);
            unsegment_fo76_static_sub_index_shapes(&mut nif, &mut report);
            report.record_timing_ms("fo76_headwear_segments", step_started);
        } else {
            stash_legacy_shader_materials(&mut nif);
            let step_started = Instant::now();
            strips_to_tri_shape(&mut nif, &mut report);
            report.record_timing_ms("strips_to_tri_shape", step_started);
            let step_started = Instant::now();
            run_legacy_skin_conversion(
                &mut nif,
                src,
                if oblivion_legacy { "oblivion" } else { &source_game },
                &target_game,
                options,
                &mut report,
            )?;
            report.record_timing_ms("legacy_skin_conversion", step_started);
            let step_started = Instant::now();
            let static_shapes = crate::skin::convert_unskinned_legacy_shapes(&mut nif);
            if static_shapes > 0 {
                report.changes.push(format!(
                    "Legacy static geometry -> FO4 geometry: converted {static_shapes} shape(s)"
                ));
            }
            report.record_timing_ms("legacy_static_geometry", step_started);
            let step_started = Instant::now();
            opaque_unflagged_legacy_vertex_alpha(&mut nif);
            legacy_shader_to_lighting(&mut nif, &mut report);
            report.record_timing_ms("legacy_shader_to_lighting", step_started);
            let step_started = Instant::now();
            normalize_legacy_particle_systems(&mut nif, &mut report);
            let emitters = crate::particle_emitters::add_fo4_mesh_emitter_data(&mut nif);
            if emitters > 0 {
                report.changes.push(format!("Particles: FO4 BSPositionData on {emitters} mesh-emitter shape(s)"));
            }
            report.record_timing_ms("legacy_particle_systems", step_started);
            name_unnamed_av_objects(&mut nif, &mut report);
            if matches!(source_game.as_str(), "fnv" | "fo3") && target_game == "fo4" {
                let step_started = Instant::now();
                normalize_legacy_furniture_markers(&mut nif, &mut report);
                report.record_timing_ms("legacy_furniture_markers", step_started);
            }
            let step_started = Instant::now();
            mark_skinned_shape_shaders(&mut nif);
            report.record_timing_ms("mark_skinned_shape_shaders", step_started);
            let step_started = Instant::now();
            if defer_legacy_source_rig_ragdoll {
                let collision_report = strip_source_rig_collision(&mut nif);
                if collision_report.stripped > 0 {
                    report.changes.push(format!(
                        "Legacy source-rig collision: stripped {} deferred ragdoll chain(s)",
                        collision_report.stripped
                    ));
                }
                report.warnings.extend(collision_report.warnings);
            } else {
                regenerate_fo4_collision(&mut nif, &source_game, &mut report);
            }
            report.record_timing_ms("regenerate_fo4_collision", step_started);
            drop_shaderless_legacy_shapes(&mut nif, &mut report);
        }
        if !skyrim_to_fo4 {
            let step_started = Instant::now();
            normalize_external_material_names(
                &mut nif,
                options.material_namespace.as_deref(),
                &options.material_namespace_paths,
                &mut report,
            );
            report.record_timing_ms("normalize_external_material_names", step_started);
        }
        if source_game == "fo76" && target_game == "fo4" {
            let step_started = Instant::now();
            prune_fo76_temp_ground_decal_shapes(&mut nif, &mut report);
            report.record_timing_ms("fo76_temp_ground_decal_shapes", step_started);
            let step_started = Instant::now();
            prune_fo76_flatwoods_skeleton_hand_helpers(&mut nif, &mut report);
            report.record_timing_ms("fo76_flatwoods_skeleton_hand_helpers", step_started);
        }
        if !skyrim_to_fo4 {
            let keep_fo76_textures =
                options.keep_fo76_materials && source_game == "fo76" && target_game == "fo4";
            let step_started = Instant::now();
            normalize_texture_sets(
                &mut nif,
                if keep_fo76_textures { "" } else { &source_game },
                &target_game,
                options.asset_prefix.as_deref(),
                &options.asset_namespace_paths,
                &mut report,
            );
            report.record_timing_ms("normalize_texture_sets", step_started);
            if source_game == "fo76" && target_game == "fo4" && (!keep_fo76_textures || options.asset_prefix.is_some()) {
                let step_started = Instant::now();
                normalize_inline_texture_paths(&mut nif, &source_game, options, &mut report);
                report.record_timing_ms("fo76_inline_texture_paths", step_started);
            }
            if matches!(source_game.as_str(), "fnv" | "fo3")
                && target_game == "fo4"
                && matches!(weapon_role, Some("melee"))
            {
                let step_started = Instant::now();
                planned_texture_emissions = close_legacy_melee_texture_gaps(
                    &mut nif,
                    src,
                    dst,
                    bgsm_output_dir,
                    &required_legacy_glow_textures,
                    &mut report,
                )?;
                report.record_timing_ms("legacy_melee_texture_closure", step_started);
            }
            if matches!(source_game.as_str(), "fnv" | "fo3") && target_game == "fo4" {
                blend_legacy_muzzle_flash_cards(&mut nif, src, &mut report);
                lower_legacy_additive_alpha_test_thresholds(&mut nif, &mut report);
            }
        }
        if source_game == "fo76" && target_game == "fo4" {
            let step_started = Instant::now();
            normalize_facegen_hair_shaders(&mut nif, &mut report);
            normalize_facegen_head_texture_sets(&mut nif, &mut report);
            report.record_timing_ms("facegen_hair_shaders", step_started);
        }
    }
    let step_started = Instant::now();
    let preserve_fo76_static_root_flag = source_game == "fo76"
        && target_game == "fo4"
        && (is_scol_aggregate_nif(src, &nif) || nif_is_facegen(&nif));
    if skyrim_to_fo4 {
        let blood = crate::skyrim_weapon::use_fo4_weapon_blood(&mut nif);
        if blood > 0 {
            report.changes.push(format!("Skyrim melee weapon: {blood} blood overlay(s) use FO4's BloodWeapon.BGSM"));
        }
    }
    if oblivion_legacy && let Some(parent) = crate::skyrim_weapon::retarget_oblivion_sheath_parent(&mut nif, options.weapon_role.as_deref() == Some("oblivion_melee")) {
        report.changes.push(format!("Oblivion weapon: sheath parent retargeted to the FO4 {parent} bone"));
    }
    normalize_fo4_root_node(
        &mut nif,
        weapon_role,
        source_game == "fo76" && target_game == "fo4",
        preserve_fo76_static_root_flag,
        &mut report,
    );
    if skyrim_to_fo4 || oblivion_legacy {
        report.rigid_shield = crate::tes_shield::align(&mut nif);
        if report.rigid_shield { report.changes.push("Aligned TES shield attachment to the FO4 skeleton".into()); }
    }
    if matches!(source_game.as_str(), "fnv" | "fo3")
        && target_game == "fo4"
        && matches!(weapon_role, Some("gun"))
    {
        crate::legacy_weapon::align_gun_axes(&mut nif);
        report
            .changes
            .push("Aligned legacy gun forward/up axes to FO4".into());
    }
    if skyrim_to_fo4 {
        if let Some(rig) = crate::skyrim_weapon::add_ranged_projectile_node(&mut nif) {
            report.changes.push(format!("Added ProjectileNode under {rig} along the shot"));
        }
    }
    report.record_timing_ms("normalize_fo4_root_node", step_started);
    if source_game == "fo76" && target_game == "fo4" {
        let step_started = Instant::now();
        normalize_fo76_fo4_scene_node_flags(&mut nif, &mut report);
        report.record_timing_ms("fo76_fo4_scene_node_flags", step_started);
    } else if matches!(source_game.as_str(), "fnv" | "fo3") && target_game == "fo4" {
        let step_started = Instant::now();
        normalize_legacy_fo4_av_flags(&mut nif, &mut report);
        report.record_timing_ms("legacy_fo4_av_flags", step_started);
    }
    let step_started = Instant::now();
    patch_addon_node_indices(&mut nif, &options.addon_index_map, &mut report);
    report.record_timing_ms("patch_addon_node_indices", step_started);
    if source_game == "fo76" && target_game == "fo4" {
        let step_started = Instant::now();
        normalize_fo76_animation_contract(&mut nif, &mut report);
        normalize_fo76_light_dimmer_tangents(&mut nif, &mut report);
        scale_fo76_photometric_lights(&mut nif, &mut report);
        report.record_timing_ms("fo76_animation_contract", step_started);
    }
    if target_game == "fo4" {
        let step_started = Instant::now();
        repair_nameless_sequence_entries(&mut nif, &mut report);
        split_shared_shaders(&mut nif, &mut report);
        report.record_timing_ms("mod_model_faults", step_started);
        let step_started = Instant::now();
        mark_skinned_shape_shaders(&mut nif);
        report.record_timing_ms("mark_skinned_shape_shaders_final", step_started);
        if source_game == "fo76" {
            let step_started = Instant::now();
            deduplicate_fo76_exact_vertices(&mut nif, &mut report);
            report.record_timing_ms("fo76_exact_vertex_dedup", step_started);
            let step_started = Instant::now();
            normalize_fo76_vertex_color_shader_flags(&mut nif, &mut report);
            report.record_timing_ms("fo76_vertex_color_shader_flags", step_started);
        }
        let step_started = Instant::now();
        reconcile_havok_bsx_flags(&mut nif, &mut report);
        report.record_timing_ms("reconcile_havok_bsx_flags", step_started);
        if source_game == "fo76" {
            let step_started = Instant::now();
            normalize_fo76_bsx_contract(&mut nif, &mut report);
            report.record_timing_ms("fo76_bsx_contract", step_started);
        } else if source_game != target_game {
            // FO76 runs this before its texture-slot pass; the other sources
            // run it once all their shaders and texture sets are final.
            let step_started = Instant::now();
            normalize_fo4_type_gated_shader_flags(&mut nif, &mut report, true);
            report.record_timing_ms("fo4_type_gated_shader_flags", step_started);
        }
    }
    if matches!(source_game.as_str(), "fnv" | "fo3") && target_game == "fo4" {
        let step_started = Instant::now();
        convert_legacy_material_controllers(&mut nif, &mut report);
        prune_legacy_material_controller_links(&mut nif, &mut report);
        detach_legacy_decal_placement_vector_nodes(&mut nif, &mut report);
        detach_legacy_blocks_without_fo4_equivalent(&mut nif, &mut report);
        prune_unreachable_legacy_blocks(&mut nif, &mut report);
        // Skinned ground models (GO.nif cloth on physics bones) come out rigid but keep the flag.
        clear_static_shape_skinned_shader_flags(&mut nif, &mut report);
        report.record_timing_ms("prune_legacy_orphans", step_started);
        if crate::legacy_terminal::is_legacy_terminal_model(&src.to_string_lossy())
            && let Some(screen) = crate::legacy_terminal::fit_legacy_terminal(&mut nif)
        {
            report.changes.push(format!(
                "Added terminal Screen:0 ({:.1} x {:.1}) over {}",
                screen.width, screen.height, screen.glass
            ));
        }
    }
    if source_game == "skyrimse" && target_game == "fo4" {
        drop_skyrim_extra_data_without_fo4_equivalent(&mut nif, &mut report);
        if crate::skyrim::retarget_autoplay_behavior_graph(&mut nif) {
            report.changes.push("Skyrim Autoplay behaviour graph -> the FO4 Autoplay project".to_string());
        }
    }

    if target_game == "fo4" {
        let step_started = Instant::now();
        if source_game != target_game {
            complete_blocks_for_header(&mut nif, &mut report);
        }
        audit_fo4_block_types(&nif, &mut report);
        report.record_timing_ms("audit_fo4_block_types", step_started);
        if !report.errors.is_empty() {
            if matches!(
                options.skin_policy,
                crate::skin::LegacySkinPolicy::PreserveSourceRig
            ) {
                return Err(ConvertFileError::PreserveSourceRig {
                    path: src.to_path_buf(),
                    reason: report.errors.join("; "),
                });
            }
            // Bail before writing: a NIF the runtime cannot load ships as a silent red "!" instead of a failure.
            report.record_timing_ms("total", total_started);
            return Ok(report);
        }
    }

    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    emit_planned_textures(&planned_texture_emissions, &mut report)?;
    let save_started = Instant::now();
    let encode_started = Instant::now();
    let bytes = nif.to_bytes()?;
    report.record_timing_ms("save_encode", encode_started);
    if let Some(converted) = converted {
        // Materials need the serialized defaults, precision and string order.
        drop(nif);
        let load_started = Instant::now();
        let mut nif = crate::io::NifReader::read_with_options(
            &bytes,
            &crate::schema::SCHEMA,
            crate::io::reader::NifReadOptions::serialized_bulk_data(),
        )?;
        nif.path = Some(dst.to_path_buf());
        *converted = Some(nif);
        report.record_timing_ms("material_handoff_decode", load_started);
        report.supported = true;
        report.record_timing_ms("total", total_started);
        return Ok(report);
    }
    let write_started = Instant::now();
    std::fs::write(dst, &bytes)?;
    report.record_timing_ms("save_write", write_started);
    if target_game == "fo4" {
        let dependencies_started = Instant::now();
        report.final_dependencies = Some(FinalNifDependencies::capture(&nif, &bytes));
        report.record_timing_ms("capture_dependencies", dependencies_started);
    }
    nif.path = Some(PathBuf::from(dst));
    report.record_timing_ms("save", save_started);
    let first_person_started = Instant::now();
    if options.emit_first_person {
        // The first-person cut reads vertices and triangles as arrays.
        nif.inflate_geometry();
    }
    emit_first_person_sibling(&nif, dst, &target_game, options, &mut report);
    report.record_timing_ms("emit_first_person_sibling", first_person_started);
    report.supported = true;
    let cleanup_started = Instant::now();
    drop(nif);
    drop(bytes);
    report.record_timing_ms("cleanup", cleanup_started);
    report.record_timing_ms("total", total_started);
    Ok(report)
}

/// Oblivion's (20.0.0.5) NiTexturingProperty materials as the FNV/FO3 shader properties the legacy face path
/// reads. A no-op on any other NIF and on one already adopted.
pub fn adopt_oblivion_face_materials(nif: &mut NifFile) -> Result<(), String> {
    if nif.header.version_packed > 0x1400_0005 || !nif.blocks.iter().any(|block| block.type_name == "NiTexturingProperty") {
        return Ok(());
    }
    if crate::tes_shield::prepare_oblivion(nif, true, None)?.is_empty() {
        Ok(())
    } else {
        Err("Oblivion face part has a dark texture layer, which needs a bake".into())
    }
}

pub fn prepare_legacy_face_part_for_fo4(nif: &mut NifFile) -> usize {
    if adopt_oblivion_face_materials(nif).is_err() {
        return 0;
    }
    stash_legacy_shader_materials(nif);
    let converted = crate::skin::convert_unskinned_legacy_shapes(nif);
    if converted == 0 {
        return 0;
    }

    let mut report = ConvertFileReport::default();
    legacy_shader_to_lighting(nif, &mut report);
    normalize_texture_sets(nif, "fnv", "fo4", None, &HashSet::new(), &mut report);
    normalize_legacy_fo4_av_flags(nif, &mut report);
    normalize_facegen_hair_shaders(nif, &mut report);
    nif.rebuild_header();
    converted
}

pub fn finalize_assembled_facegeom_for_fo4(nif: &mut NifFile) {
    let mut report = ConvertFileReport::default();
    normalize_legacy_fo4_av_flags(nif, &mut report);
    normalize_facegen_hair_shaders(nif, &mut report);
    nif.rebuild_header();
}

fn run_legacy_skin_conversion(
    nif: &mut NifFile,
    source_path: &Path,
    source_game: &str,
    target_game: &str,
    options: &ConvertFileOptions,
    report: &mut ConvertFileReport,
) -> Result<(), ConvertFileError> {
    if target_game != "fo4" || !matches!(source_game, "fnv" | "fo3" | "oblivion" | "skyrimse") {
        return Ok(());
    }
    if matches!(
        options.skin_policy,
        crate::skin::LegacySkinPolicy::TranslateSkeleton
    ) && options.translation_maps_dir.is_none()
    {
        return Ok(());
    }
    if matches!(source_game, "fnv" | "fo3")
        && matches!(options.skin_policy, crate::skin::LegacySkinPolicy::TranslateSkeleton)
    {
        drop_legacy_engine_toggled_shapes(nif, report);
    }
    if matches!(source_game, "fnv" | "fo3") {
        let morphed = crate::skin::ripple::skin_unskinned_morph_shapes(nif);
        if morphed > 0 {
            ensure_root_bsx_flags(nif, 0, BSX_ANIMATED_FLAG);
            report.changes.push(format!("Legacy morph ripple: skinned {morphed} unskinned morph shape(s) to their own bone"));
        }
    }

    let translate_started = Instant::now();
    let skin_report = crate::skin::convert_legacy_skin_for_games_with_policy(
        nif,
        options.translation_maps_dir.as_deref(),
        source_game,
        target_game,
        options.auto_skin_reference_body.as_deref(),
        options.morph_weight_cap,
        options.skin_policy,
    )
    .map_err(|error| match error {
        crate::skin::ConvertLegacySkinError::PreserveSourceRig(reason) => {
            ConvertFileError::PreserveSourceRig {
                path: source_path.to_path_buf(),
                reason,
            }
        }
        other => ConvertFileError::LegacySkin(other),
    })?;
    report.record_timing_ms("skin_translate", translate_started);
    if skin_report.shapes_skinned > 0 {
        let source_label = if matches!(
            options.skin_policy,
            crate::skin::LegacySkinPolicy::PreserveSourceRig
        ) {
            "Source-rig skin"
        } else if source_game == "skyrimse" {
            "Skyrim skin"
        } else {
            "Legacy skin"
        };
        report.changes.push(format!(
            "{source_label} -> FO4 skin: skinned {} shape(s), repacked {} vertex/vertices",
            skin_report.shapes_skinned, skin_report.vertices_repacked
        ));
    }
    report.shapes_skinned += skin_report.shapes_skinned;
    report.vertices_repacked += skin_report.vertices_repacked;
    report.bones_remapped += skin_report.bones_remapped;
    report.bones_dropped_unmapped += skin_report.bones_dropped_unmapped;
    report.weights_redistributed += skin_report.weights_redistributed;
    report.vertices_morph_weighted += skin_report.vertices_morph_weighted;
    report.warnings.extend(skin_report.warnings);
    if skin_report.ripple_bones > 0 {
        report.changes.push(format!(
            "Legacy morph ripple -> {} bone(s) in the Idle sequence (worst offset {:.2} units)",
            skin_report.ripple_bones, skin_report.ripple_error
        ));
    }

    if skin_report.shapes_translated > 0 {
        rebind_translated_skin(nif, source_path, options, report, source_game);
    }
    Ok(())
}

const SKYRIM_PARTITION_BODY: u64 = 32;
const SKYRIM_PARTITION_FEET: u64 = 37;

fn skyrim_naked_feet_path(nif: &NifFile, src: &Path, source_root: &Path, female: bool) -> Option<PathBuf> {
    // Creature bodies and hair also skin to partition 32; only worn armour/clothing bodies
    // (meshes/[dlc../]armor|clothes/...) hide the wearer's feet.
    let folders = src.parent()?.iter().map(|part| part.to_string_lossy().to_ascii_lowercase()).collect::<Vec<_>>();
    let mesh_folders = &folders[folders.iter().rposition(|part| part == "meshes").map_or(0, |index| index + 1)..];
    if !mesh_folders.iter().any(|part| part == "armor" || part == "clothes") {
        return None;
    }
    let partitions: Vec<u64> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSDismemberSkinInstance")
        .flat_map(|skin| match skin.get_field("Partitions") {
            Some(NifValue::Array(parts)) => parts
                .iter()
                .filter_map(|part| match part {
                    NifValue::Struct(fields) => value_u64(fields.get("Body Part")),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        })
        .collect();
    if !partitions.contains(&SKYRIM_PARTITION_BODY) || partitions.contains(&SKYRIM_PARTITION_FEET) {
        return None;
    }
    let stem = src.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default().to_ascii_lowercase();
    if stem.starts_with("1stperson") {
        return None;
    }
    let (base, weight) = match stem.rsplit_once('_') {
        Some((base, weight @ ("0" | "1"))) => (base, weight),
        _ => (stem.as_str(), "1"),
    };
    // The name still tells for a model no ARMA lists, or lists for both sexes (Nocturnal's `outfitf_1`).
    let gender = if female || base.ends_with('f') || base.contains("female") { "female" } else { "male" };
    Some(source_root.join(format!("meshes/actors/character/character assets/{gender}feet_{weight}.nif")))
}

fn naked_feet_material_name(feet_shader_id: usize) -> String {
    format!("feet_{feet_shader_id}")
}

/// Material sidecar names (`feet_<feet shader block id>.<ext>`, after the `<nif>_` prefix) the
/// naked-feet pass can add to this source NIF, so the NIF phase can reserve them up front.
pub fn skyrim_naked_feet_material_names(source: &NifFile, src: &Path, source_root: &Path, female: bool) -> Vec<String> {
    let Some(feet) = skyrim_naked_feet_path(source, src, source_root, female).and_then(|path| NifFile::load(path).ok()) else {
        return Vec::new();
    };
    feet.blocks
        .iter()
        .filter_map(|block| {
            let extension = match block.type_name.as_str() {
                "BSLightingShaderProperty" => "bgsm",
                "BSEffectShaderProperty" => "bgem",
                _ => return None,
            };
            Some(format!("{}.{extension}", naked_feet_material_name(block.block_id)))
        })
        .collect()
}

/// Skyrim body armour (partition 32) stops at the ankles and the skin's feet addon (slot 37) draws the feet. FO4's BODY
/// slot replaces the whole naked body, so the converted armour gets the source naked feet.
fn add_skyrim_naked_feet(
    nif: &mut NifFile,
    src: &Path,
    source_root: &Path,
    female: bool,
    tag_materials: bool,
    report: &mut ConvertFileReport,
) {
    let Some(feet_path) = skyrim_naked_feet_path(nif, src, source_root, female) else {
        return;
    };
    let Ok(feet) = NifFile::load(feet_path.clone()) else {
        report.warnings.push(format!("Skyrim body armour has no feet and {} did not load", feet_path.display()));
        return;
    };
    let shapes: Vec<usize> = feet
        .blocks
        .iter()
        .filter(|shape| {
            field_ref(shape, "Skin")
                .or_else(|| field_ref(shape, "Skin Instance"))
                .and_then(|id| feet.get_block(id as usize))
                .is_some_and(|skin| skin.type_name == "BSDismemberSkinInstance")
        })
        .map(|shape| shape.block_id)
        .collect();
    if shapes.is_empty() {
        return;
    }
    let id_map = crate::operations::copy::copy_skinned_shapes(&feet, &shapes, nif);
    if tag_materials {
        for (&feet_id, &copied) in &id_map {
            if matches!(feet.blocks[feet_id].type_name.as_str(), "BSLightingShaderProperty" | "BSEffectShaderProperty") {
                crate::skyrim::tag_material_name(&mut nif.blocks[copied], naked_feet_material_name(feet_id));
            }
        }
    }
    report.changes.push(format!(
        "Skyrim body armour: added the naked feet from {} (FO4's BODY slot hides the naked body's feet)",
        feet_path.display()
    ));
}

/// FO3/FNV body meshes carry geometry their engine shows only on demand: meat caps (dismember partitions 100-299) and the
/// `PipBoyOn` wrist, often with an exporter suffix (`pipboyon:0`, `pipboyon1:0`). FO4 draws every shape and takes caps from the BPTD, so these shapes are unlinked and left for the
/// orphan prune.
fn drop_legacy_engine_toggled_shapes(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let is_cap_partition = |part: &NifValue| match part {
        NifValue::Struct(fields) => value_u64(fields.get("Body Part")).is_some_and(|id| (100..300).contains(&id)),
        _ => false,
    };
    let doomed: HashSet<i32> = nif
        .blocks
        .iter()
        .filter(|shape| {
            if matches!(shape.get_field("Name"), Some(NifValue::String(name)) if name.get(..8).is_some_and(|start| start.eq_ignore_ascii_case("pipboyon"))) {
                return true;
            }
            let Some(NifValue::Ref(skin)) = shape.get_field("Skin Instance") else { return false };
            let Some(skin) = nif.get_block(*skin as usize).filter(|skin| skin.type_name == "BSDismemberSkinInstance") else {
                return false;
            };
            matches!(skin.get_field("Partitions"), Some(NifValue::Array(parts)) if !parts.is_empty() && parts.iter().all(is_cap_partition))
        })
        .map(|shape| shape.block_id as i32)
        .collect();
    if doomed.is_empty() {
        return;
    }
    for node in nif.blocks.iter_mut() {
        let Some(NifValue::Array(children)) = node.fields.get_mut("Children") else { continue };
        let before = children.len();
        children.retain(|child| !matches!(child, NifValue::Ref(id) if doomed.contains(id)));
        if children.len() != before {
            let count = children.len() as u64;
            node.set_field("Num Children", NifValue::UInt(count));
        }
    }
    report.changes.push(format!(
        "Legacy meat-cap / PipBoyOn shapes: unlinked {} shape(s) FO4 would always draw",
        doomed.len()
    ));
}

/// Body, head + head rear, and hands the skin retarget fits outfits against, read beside the target skeleton.
const MALE_RETARGET_REFERENCES: (&str, [&str; 2], &str) = ("malebody.nif", ["basemalehead.nif", "faceparts/maleheadrear.nif"], "malehands.nif");
const FEMALE_RETARGET_REFERENCES: (&str, [&str; 2], &str) =
    ("femalebody.nif", ["basefemalehead.nif", "faceparts/femaleheadrear.nif"], "femalehands.nif");
/// HumanChildRace's (SkinChildNaked: one body and hands for both sexes). Its neck seam is ~0.5 narrower and lower than the
/// adult's; a collar fitted to the adult seam would stand off the neck as a ring.
const CHILD_MALE_RETARGET_REFERENCES: (&str, [&str; 2], &str) =
    ("childbody.nif", ["childmalehead.nif", "faceparts/childheadrear.nif"], "childhands.nif");
const CHILD_FEMALE_RETARGET_REFERENCES: (&str, [&str; 2], &str) =
    ("childbody.nif", ["childfemalehead.nif", "faceparts/childheadrear.nif"], "childhands.nif");
/// Relative to `meshes/`.
const PIPBOY_RETARGET_REFERENCE: &str = "pipboy/characterassets/pipboylowplayer.nif";

/// Data-relative paths of every reference NIF the skin retarget reads beside the target skeleton and the power armor
/// frame. A target store that materializes only the skeleton leaves them out: outfits then skip the neck weld, body
/// conform and Pip-Boy sleeve.
pub fn skin_retarget_reference_paths() -> Vec<String> {
    let power_armor = ["skeleton.nif", POWER_ARMOR_FRAME].into_iter().chain(POWER_ARMOR_REFERENCE_PIECES);
    [MALE_RETARGET_REFERENCES, FEMALE_RETARGET_REFERENCES, CHILD_MALE_RETARGET_REFERENCES, CHILD_FEMALE_RETARGET_REFERENCES]
        .into_iter()
        .flat_map(|(body, head, hands)| [body, head[0], head[1], hands])
        .map(|file| format!("meshes/actors/character/characterassets/{file}"))
        .chain(std::iter::once(format!("meshes/{PIPBOY_RETARGET_REFERENCE}")))
        .chain(power_armor.map(|file| format!("meshes/actors/powerarmor/characterassets/{file}")))
        .collect()
}

/// The race's naked body (Skyrim `character assets/`, FNV/FO3 `characters/_male/`): like vanilla `malebody.nif` it has no
/// Pip-Boy sleeve sub-segments.
/// shortcut: decided by the source path's folder; pass it in from the RACE skin ARMA if a mod keeps race skins elsewhere.
fn is_race_skin_body(source_path: &Path) -> bool {
    let path = source_path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    path.contains("actors/character/character assets/") || path.contains("characters/_male/")
}

/// The vanilla set whose silhouette legacy power armor takes on the frame, beside the power armor skeleton.
/// shortcut: one set (T-51, the T-51b's own) for every legacy suit; pick per suit (T-45 for T-45d, X-01 for
/// the Enclave's) if the T-51 cross-sections read wrong on them.
const POWER_ARMOR_REFERENCE_PIECES: [&str; 5] =
    ["mods/pa_t51_body.nif", "mods/pa_t51_larm.nif", "mods/pa_t51_rarm.nif", "mods/pa_t51_lleg.nif", "mods/pa_t51_rleg.nif"];
const POWER_ARMOR_FRAME: &str = "frame.nif";

fn rebind_translated_skin(
    nif: &mut NifFile,
    source_path: &Path,
    options: &ConvertFileOptions,
    report: &mut ConvertFileReport,
    source_game: &str,
) {
    if !matches!(
        options.skin_policy,
        crate::skin::LegacySkinPolicy::TranslateSkeleton
    ) {
        return;
    }
    let legacy_head = matches!(source_game, "fnv" | "fo3");
    let Some(skeleton_path) = options.target_skeleton.as_deref() else {
        report.warnings.push(
            "Translated skin kept its source-game bind matrices: no target_skeleton supplied"
                .to_string(),
        );
        return;
    };
    let loads_started = Instant::now();
    let references = &options.reference_nifs;
    let skeleton = match references.load(skeleton_path) {
        Ok(skeleton) => skeleton,
        Err(error) => {
            report.warnings.push(format!(
                "Translated skin kept its source-game bind matrices: load {} failed: {error}",
                skeleton_path.display()
            ));
            return;
        }
    };

    // The retarget reads vertices and binds as model space.
    crate::skeleton_repose::move_skin_space_to_model_space(nif, legacy_head);
    // A first-person model (Skyrim's own 1st-person armour) has no neck seam or Pip-Boy sleeve; it
    // only takes the 3rd-person body's weight helpers and is cut to the arms after the rebind.
    let first_person = skeleton_path.to_string_lossy().to_ascii_lowercase().contains("_1stperson");
    let power_armor = options.power_armor_piece.filter(|_| legacy_head && !first_person);
    // Power armor's head is the frame's, not the converted face: the retarget moves it with the head joint.
    let head_fit = match source_game {
        "skyrimse" => crate::tes_shield::skyrim_head_fit(source_path, options.child_model),
        _ => crate::tes_shield::legacy_head_fit(source_game, options.child_model),
    };
    if let Some(fit) = head_fit.filter(|_| !first_person && power_armor.is_none()) {
        let placed = crate::skin_retarget::place_legacy_head_share(nif, fit.origin, |p| fit.bake(p.map(|c| c as f32)).map(f64::from));
        if placed > 0 {
            report.changes.push(format!("{source_game} head weights -> the converted face's head frame: {placed} vertices"));
        }
    }
    let third_person_assets = if first_person {
        skeleton_path.parent().and_then(Path::parent).and_then(Path::parent).map(|character| character.join("characterassets"))
    } else {
        skeleton_path.parent().map(Path::to_path_buf)
    };
    let (body_file, head_files, hands_file) = match (options.child_model, options.female_model) {
        (false, false) => MALE_RETARGET_REFERENCES,
        (false, true) => FEMALE_RETARGET_REFERENCES,
        (true, false) => CHILD_MALE_RETARGET_REFERENCES,
        (true, true) => CHILD_FEMALE_RETARGET_REFERENCES,
    };
    let body = third_person_assets.as_ref().and_then(|dir| references.load(&dir.join(body_file)).ok());
    let body = body.as_deref();
    let head: Vec<Arc<NifFile>> = match third_person_assets.as_ref().filter(|_| !first_person) {
        Some(dir) => head_files.iter().filter_map(|part| references.load(&dir.join(part)).ok()).collect(),
        None => Vec::new(),
    };
    let head: Vec<&NifFile> = head.iter().map(Arc::as_ref).collect();
    let hands = third_person_assets.as_ref().filter(|_| !first_person).and_then(|dir| references.load(&dir.join(hands_file)).ok());
    let pipboy = third_person_assets
        .as_ref()
        .and_then(|dir| dir.ancestors().nth(3).map(|meshes| meshes.join(PIPBOY_RETARGET_REFERENCE)))
        .and_then(|path| references.load(&path).ok());
    report.record_timing_ms("skin_rebind_load_references", loads_started);
    let step_started = Instant::now();
    let race_skin = is_race_skin_body(source_path);
    // Skeleton path, sex and child select every reference above, including missing parts cached by load().
    // Race skins use the neck seam but do not conform to the target body.
    let cell = references.skin.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry((skeleton_path.to_path_buf(), options.female_model, options.child_model, race_skin)).or_default().clone();
    let reference = cell.get_or_init(|| crate::skin_retarget::SkinReference::new(
        &skeleton, body.filter(|_| !first_person), &head, hands.as_deref(), pipboy.as_deref(), race_skin,
    ));
    let retarget = crate::skin_retarget::retarget_with_reference(nif, reference, power_armor.is_some());
    // The envelope is of converted FO3/FNV adult heads.
    if legacy_head && options.rigid_headgear && !options.child_model && power_armor.is_none() && !first_person {
        let fit = crate::skin_retarget::fit_head_gear(nif, reference);
        match fit.rigid {
            Some((scale, moved)) if fit.vertices > 0 => report.changes.push(format!("Head gear over the converted heads' envelope: {} vertices scaled {scale:.3}, moved up to {moved:.2}", fit.vertices)),
            None if fit.vertices > 0 => report.changes.push(format!("Head gear pushed out of the converted heads' soft envelope like cloth: {} vertices", fit.vertices)),
            _ => {}
        }
    }
    if retarget.vertices > 0 {
        report.changes.push(format!(
            "Skin retarget -> target skeleton proportions: {} vertices in {} shape(s), max shift {:.2}, {} conformed to the body surface, {} welded to the neck seam, {} to the wrist seams, {} sleeve triangle(s) with the Pip-Boy sub-segments",
            retarget.vertices, retarget.shapes, retarget.max_shift, retarget.conformed_vertices, retarget.neck_vertices, retarget.wrist_vertices, retarget.pipboy_sleeve_triangles
        ));
    }
    if power_armor.is_some() {
        let pieces: Result<Vec<Arc<NifFile>>, _> = POWER_ARMOR_REFERENCE_PIECES.iter().map(|piece| references.load(&skeleton_path.with_file_name(piece))).collect();
        match pieces {
            Ok(pieces) => {
                let pieces: Vec<&NifFile> = pieces.iter().map(Arc::as_ref).collect();
                let frame = references.load(&skeleton_path.with_file_name(POWER_ARMOR_FRAME));
                if let Err(error) = &frame {
                    report.warnings.push(format!("Power armor fitted without clearing the frame: load {POWER_ARMOR_FRAME} failed: {error}"));
                }
                let envelope = crate::skin_retarget::fit_power_armor_envelope(nif, &skeleton, &pieces, frame.as_deref().ok().filter(|_| power_armor != Some(crate::skin_retarget::PowerArmorPiece::Helmet)));
                report.changes.push(format!(
                    "Power armor envelope -> vanilla piece sizes: {} vertices scaled {:.2} to {:.2}; {} pushed out over frame parts poking through",
                    envelope.vertices, envelope.min_scale, envelope.max_scale, envelope.covered
                ));
            }
            Err(error) => report.warnings.push(format!("Power armor kept its authored girth: load reference pieces failed: {error}")),
        }
    }
    if let Some(body) = body.filter(|_| retarget.shapes > 0) {
        let seam_meshes = (!first_person).then(|| std::iter::once(body).chain(head.iter().copied()).chain(hands.as_deref()));
        let (morphed, seam) = reference.fit_weights(nif, &skeleton, body, seam_meshes);
        if morphed > 0 {
            report.changes.push(format!("Body weight morph: {morphed} vertices share their weights with the FO4 body's _skin helpers"));
        }
        if seam > 0 {
            report.changes.push(format!("Seam weights: {seam} collar, cuff and glove vertices follow the FO4 neck, wrist and hand bones"));
        }
    }
    report.record_timing_ms("skin_retarget_and_weights", step_started);
    let step_started = Instant::now();
    if first_person {
        crate::skin::first_person::fold_bones_missing_from(nif, &skeleton);
    }
    if let Some(piece) = power_armor {
        let moved = crate::skin_retarget::ride_vanilla_piece_bones(nif, piece);
        if moved > 0 {
            report.changes.push(format!("Power armor {} skin: {moved} bone(s) a vanilla piece never rides moved to the chest", piece.name()));
        }
    }
    let rebind = crate::skeleton_repose::rebind_skin_to_skeleton(nif, &skeleton);
    report.record_timing_ms("skin_rebind", step_started);
    if first_person && crate::skin::first_person::cut_to_arms(nif) {
        report.changes.push("First-person model cut to its arm geometry".to_string());
    }
    if let Some(piece) = power_armor {
        if crate::skin_retarget::cut_to_power_armor_piece(nif, piece) {
            report.changes.push(format!("Power armor model cut to its {} piece", piece.name()));
        } else {
            report.errors.push(format!("Power armor model has no {} geometry", piece.name()));
        }
        crate::skin_retarget::add_power_armor_connect_points(nif, piece);
    }
    if rebind.rebound > 0 {
        report.changes.push(format!(
            "Skin rebind -> target skeleton rest pose: {} bind matrix/matrices",
            rebind.rebound
        ));
    }
    if !rebind.unmatched.is_empty() {
        report.warnings.push(format!(
            "Skin rebind: {} bone(s) absent from {} kept their source bind: {}",
            rebind.unmatched.len(),
            skeleton_path.display(),
            rebind.unmatched.join(", ")
        ));
    }
}

fn strip_source_rig_collision(nif: &mut NifFile) -> crate::skyrim_collision::SkyrimCollisionReport {
    let remove = nif
        .blocks
        .iter()
        .filter(|block| block.type_name.starts_with("bhk"))
        .map(|block| block.block_id)
        .collect::<Vec<_>>();
    if remove.is_empty() {
        return crate::skyrim_collision::SkyrimCollisionReport::default();
    }
    let stripped = nif
        .blocks
        .iter()
        .filter(|block| {
            matches!(
                block.type_name.as_str(),
                "bhkCollisionObject"
                    | "bhkBlendCollisionObject"
                    | "bhkPCollisionObject"
                    | "bhkSPCollisionObject"
            )
        })
        .count();
    nif.remove_blocks(&remove);
    crate::skyrim_collision::SkyrimCollisionReport {
        converted: 0,
        stripped,
        warnings: vec![
            "Preserve-source-rig skin policy stripped legacy creature collision; ragdoll conversion is a separate gate"
                .to_string(),
        ],
    }
}

fn should_defer_legacy_source_rig_ragdoll(
    nif: &NifFile,
    source_game: &str,
    target_game: &str,
    skin_policy: crate::skin::LegacySkinPolicy,
) -> bool {
    matches!(source_game, "fnv" | "fo3" | "oblivion")
        && target_game == "fo4"
        && matches!(
            skin_policy,
            crate::skin::LegacySkinPolicy::PreserveSourceRig
        )
        && (source_game == "oblivion" || crate::skyrim::contains_skinned_geometry(nif)
            || nif.blocks.iter().any(|block| {
                matches!(
                    block.type_name.as_str(),
                    "bhkBlendCollisionObject" | "bhkRagdollConstraint"
                )
            }))
}

fn emit_first_person_sibling(
    nif: &NifFile,
    dst: &Path,
    target_game: &str,
    options: &ConvertFileOptions,
    report: &mut ConvertFileReport,
) {
    if !options.emit_first_person || target_game != "fo4" {
        return;
    }

    match crate::skin::first_person::emit(nif, dst, options.first_person_reference.as_deref()) {
        Ok(Some(path)) => {
            report.emitted_first_person = Some(path);
            report
                .changes
                .push("Emitted first-person NIF sibling".to_string());
        }
        Ok(None) => report
            .warnings
            .push("emit_first_person requested but no arm-weighted geometry was found".to_string()),
        Err(error) => report
            .warnings
            .push(format!("first-person NIF emission failed: {error}")),
    }
}

/// Reconciles every `BSValueNode` addon-node block, unconditionally because FO76 names can carry whitespace before the
/// index. The `@#N` suffix is identity (several nodes can share one numeric add-on index), so it survives normalization
/// and remapping. Mapped nodes get `Value = new` and name `AddOnNode<new>`; unmapped ones keep `Value = old`.
fn patch_addon_node_indices(
    nif: &mut NifFile,
    index_map: &HashMap<i64, i64>,
    report: &mut ConvertFileReport,
) {
    let mut renamed_nodes = HashMap::new();
    for block in &mut nif.blocks {
        if block.type_name != "BSValueNode" {
            continue;
        }
        let Some(name) = string_field(block, "Name") else {
            continue;
        };
        let Some((old_index, digits)) = addon_node_index(&name) else {
            continue;
        };
        match index_map.get(&old_index).copied() {
            Some(new_index) => {
                let normalized = normalized_addon_node_name(&name, &new_index.to_string());
                block.set_field("Value", NifValue::Int(new_index));
                block.set_field("Name", NifValue::String(normalized.clone()));
                if normalized != name {
                    renamed_nodes.insert(name.clone(), normalized);
                }
                report.changes.push(format!(
                    "BSValueNode AddOnNode{old_index} -> AddOnNode{new_index} (Value {old_index} -> {new_index})"
                ));
            }
            None => {
                let normalized = normalized_addon_node_name(&name, digits);
                let current_value = int_field(block, "Value");
                if current_value != Some(old_index) {
                    block.set_field("Value", NifValue::Int(old_index));
                    report.changes.push(format!(
                        "BSValueNode {name} Value {} -> {old_index}",
                        current_value
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "<missing>".to_string())
                    ));
                }
                if normalized != name {
                    report
                        .changes
                        .push(format!("BSValueNode {name} -> {normalized}"));
                    block.set_field("Name", NifValue::String(normalized.clone()));
                    renamed_nodes.insert(name, normalized);
                }
            }
        }
    }

    if renamed_nodes.is_empty() {
        return;
    }

    let mut references = 0usize;
    for block in &mut nif.blocks {
        if block.type_name == "NiControllerSequence" {
            if let Some(NifValue::String(name)) = block.get_field("Accum Root Name").cloned()
                && let Some(normalized) = renamed_nodes.get(&name)
            {
                block.set_field("Accum Root Name", NifValue::String(normalized.clone()));
                references += 1;
            }
            if let Some(NifValue::Array(mut entries)) =
                block.get_field("Controlled Blocks").cloned()
            {
                let mut changed = false;
                for entry in &mut entries {
                    let NifValue::Struct(fields) = entry else {
                        continue;
                    };
                    let Some(NifValue::String(name)) = fields.get("Node Name") else {
                        continue;
                    };
                    let Some(normalized) = renamed_nodes.get(name) else {
                        continue;
                    };
                    fields.insert(
                        "Node Name".to_string(),
                        NifValue::String(normalized.clone()),
                    );
                    changed = true;
                    references += 1;
                }
                if changed {
                    block.set_field("Controlled Blocks", NifValue::Array(entries));
                }
            }
        } else if block.type_name == "NiDefaultAVObjectPalette"
            && let Some(NifValue::Array(mut entries)) = block.get_field("Objs").cloned()
        {
            let mut changed = false;
            for entry in &mut entries {
                let NifValue::Struct(fields) = entry else {
                    continue;
                };
                let Some(NifValue::String(name)) = fields.get("Name") else {
                    continue;
                };
                let Some(normalized) = renamed_nodes.get(name) else {
                    continue;
                };
                fields.insert("Name".to_string(), NifValue::String(normalized.clone()));
                changed = true;
                references += 1;
            }
            if changed {
                block.set_field("Objs", NifValue::Array(entries));
            }
        }
    }
    if references > 0 {
        report.changes.push(format!(
            "BSValueNode: propagated add-on node renames to {references} animation name reference(s)"
        ));
    }
}

fn normalize_fo76_light_dimmer_tangents(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let data_ids = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "NiLightDimmerController")
        .filter_map(|controller| {
            let interpolator = nif.get_block(field_ref(controller, "Interpolator")? as usize)?;
            if interpolator.type_name != "NiFloatInterpolator" {
                return None;
            }
            let data = nif.get_block(field_ref(interpolator, "Data")? as usize)?;
            (data.type_name == "NiFloatData").then_some(data.block_id)
        })
        .collect::<BTreeSet<_>>();
    let mut repaired = 0;
    for id in data_ids {
        let Some(NifValue::Struct(data)) = nif.blocks[id].get_field_mut("Data") else {
            continue;
        };
        if value_u64(data.get("Interpolation")) != Some(2) {
            continue;
        }
        let Some(NifValue::Array(keys)) = data.get_mut("Keys") else {
            continue;
        };
        if !keys.iter().all(|key| {
            matches!(key, NifValue::Struct(key) if value_f64(key.get("Value")).is_some_and(|v| v >= 0.0))
        }) {
            continue;
        }
        for key in keys {
            let NifValue::Struct(key) = key else {
                continue;
            };
            if value_f64(key.get("Value")) != Some(0.0) {
                continue;
            }
            // FO4 reads Forward as incoming and Backward as outgoing, without clamping negative light.
            for tangent in ["Forward", "Backward"] {
                if value_f64(key.get(tangent)).is_some_and(|value| {
                    if tangent == "Forward" {
                        value > 0.0
                    } else {
                        value < 0.0
                    }
                }) {
                    key.insert(tangent.into(), NifValue::Float(0.0));
                    repaired += 1;
                }
            }
        }
    }
    if repaired > 0 {
        report.changes.push(format!(
            "FO76 light dimmer: repaired {repaired} zero-key tangent(s) that produce negative light"
        ));
    }
}

/// FO76 keeps a model light's dimmer in candela, FO4 as a factor near 1. Same relation as the `FNAM` of a converted
/// `LIGH`: 1.0 is 5 lux at the light's radius.
fn scale_fo76_photometric_lights(nif: &mut NifFile, report: &mut ConvertFileReport) {
    // shortcut: weaker lights keep their value, FO4's own explosions reach 11; lower it once one of them is proven too bright
    const FO4_BRIGHTEST: f64 = 12.0;
    const UNITS_PER_METRE: f64 = 69.99;
    let mut scaled = HashSet::new();
    let mut lights = 0;
    for id in 0..nif.blocks.len() {
        let light = &nif.blocks[id];
        if !matches!(light.type_name.as_str(), "NiPointLight" | "NiSpotLight") {
            continue;
        }
        let Some(NifValue::Struct(specular)) = light.get_field("Specular Color") else {
            continue;
        };
        // The radius sits in the specular color's red.
        let radius = value_f64(specular.get("r")).unwrap_or(0.0);
        if radius <= 0.0 {
            continue;
        }
        let interpolators = light_dimmer_interpolators(nif, light);
        let peak = interpolators
            .iter()
            .flat_map(|&interpolator| dimmer_curve_values(nif, interpolator))
            .chain(value_f64(light.get_field("Dimmer")))
            .fold(0.0, f64::max);
        if peak <= FO4_BRIGHTEST {
            continue;
        }
        let factor = 1.0 / (5.0 * (radius / UNITS_PER_METRE).powi(2));
        scale_float(nif.blocks[id].get_field_mut("Dimmer"), factor);
        for interpolator in interpolators {
            if !scaled.insert(interpolator) {
                continue;
            }
            // An interpolator without a value holds the lowest float.
            if value_f64(nif.blocks[interpolator].get_field("Value")).is_some_and(|v| v > 0.0) {
                scale_float(nif.blocks[interpolator].get_field_mut("Value"), factor);
            }
            let Some(data) = field_ref(&nif.blocks[interpolator], "Data").filter(|&d| d >= 0) else {
                continue;
            };
            if !scaled.insert(data as usize) {
                continue;
            }
            let Some(NifValue::Struct(group)) =
                nif.blocks.get_mut(data as usize).and_then(|block| block.get_field_mut("Data"))
            else {
                continue;
            };
            if let Some(NifValue::Array(keys)) = group.get_mut("Keys") {
                for key in keys {
                    if let NifValue::Struct(key) = key {
                        for field in ["Value", "Forward", "Backward"] {
                            scale_float(key.get_mut(field), factor);
                        }
                    }
                }
            }
        }
        lights += 1;
    }
    if lights > 0 {
        report.changes.push(format!(
            "FO76 light intensity: {lights} model light(s) brought from candela to FO4's dimmer"
        ));
    }
}

fn scale_float(value: Option<&mut NifValue>, factor: f64) {
    if let Some(NifValue::Float(value)) = value {
        *value *= factor;
    }
}

fn light_dimmer_interpolators(nif: &NifFile, light: &NifBlock) -> BTreeSet<usize> {
    const DIMMER: &str = "NiLightDimmerController";
    let mut found = BTreeSet::new();
    let mut seen = HashSet::new();
    let mut next = field_ref(light, "Controller");
    while let Some(controller) =
        next.filter(|&id| id >= 0 && seen.insert(id)).and_then(|id| nif.get_block(id as usize))
    {
        if controller.type_name == DIMMER {
            found.extend(field_ref(controller, "Interpolator"));
        }
        next = field_ref(controller, "Next Controller");
    }
    if let Some(name) = string_field(light, "Name").filter(|name| !name.is_empty()) {
        for sequence in nif.blocks.iter().filter(|block| block.type_name == "NiControllerSequence") {
            for entry in value_array(sequence.get_field("Controlled Blocks")) {
                let NifValue::Struct(entry) = entry else { continue };
                let is = |field: &str, wanted: &str| {
                    entry.get(field).and_then(nif_value_string).is_some_and(|text| text == wanted)
                };
                if is("Node Name", &name) && is("Controller Type", DIMMER) {
                    found.extend(value_ref(entry.get("Interpolator")));
                }
            }
        }
    }
    found
        .into_iter()
        .filter(|&id| id >= 0)
        .map(|id| id as usize)
        .filter(|&id| nif.get_block(id).is_some_and(|block| block.type_name == "NiFloatInterpolator"))
        .collect()
}

fn dimmer_curve_values(nif: &NifFile, interpolator: usize) -> Vec<f64> {
    let block = &nif.blocks[interpolator];
    let mut values: Vec<f64> = value_f64(block.get_field("Value")).into_iter().collect();
    let data = field_ref(block, "Data").filter(|&id| id >= 0).and_then(|id| nif.get_block(id as usize));
    if let Some(NifValue::Struct(group)) = data.and_then(|data| data.get_field("Data")) {
        for key in value_array(group.get("Keys")) {
            if let NifValue::Struct(key) = key {
                values.extend(value_f64(key.get("Value")));
            }
        }
    }
    values
}

fn normalize_fo76_animation_contract(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let manager_ids = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "NiControllerManager")
        .map(|block| block.block_id)
        .collect::<Vec<_>>();
    let reachable_before =
        (!manager_ids.is_empty()).then(|| reachable_block_ids_excluding(nif, &HashSet::new()));
    let mut names = HashMap::new();
    for block in nif
        .blocks
        .iter()
        .filter(|block| crate::schema::SCHEMA.is_subtype_of(&block.type_name, "NiAVObject"))
    {
        if let Some(name) = string_field(block, "Name").filter(|name| !name.is_empty()) {
            names.entry(name).or_insert(block.block_id);
        }
    }

    let mut target_repairs = Vec::new();
    for owner in &nif.blocks {
        if !crate::schema::SCHEMA.is_subtype_of(&owner.type_name, "NiObjectNET") {
            continue;
        }
        let mut controller = field_ref(owner, "Controller").unwrap_or(-1);
        let mut seen = HashSet::new();
        while controller >= 0 && seen.insert(controller) {
            let Some(controller_block) = nif.get_block(controller as usize) else {
                break;
            };
            if !crate::schema::SCHEMA.is_subtype_of(&controller_block.type_name, "NiTimeController")
            {
                break;
            }
            if field_ref(controller_block, "Target") != Some(owner.block_id as i32) {
                target_repairs.push((controller as usize, owner.block_id));
            }
            controller = field_ref(controller_block, "Next Controller").unwrap_or(-1);
        }
    }
    for (controller_id, target_id) in &target_repairs {
        if let Some(controller) = nif.blocks.get_mut(*controller_id) {
            controller.set_field("Target", NifValue::Ref(*target_id as i32));
        }
    }

    let mut manager_links = 0usize;
    let mut invalid_entries = 0usize;
    let mut sorted_sequences = 0usize;
    let mut accum_roots = 0usize;
    let mut palettes = 0usize;
    let mut extra_targets = 0usize;

    for manager_id in manager_ids {
        let Some(manager) = nif.get_block(manager_id) else {
            continue;
        };
        let manager_target = field_ref(manager, "Target")
            .filter(|target| *target >= 0)
            .map(|target| target as usize);
        let manager_target_name = manager_target
            .and_then(|target| nif.get_block(target))
            .and_then(|target| string_field(target, "Name"));
        let sequence_ids = ref_array(manager.get_field("Controller Sequences"));
        let palette_id = field_ref(manager, "Object Palette")
            .filter(|target| *target >= 0)
            .map(|target| target as usize);
        let multitarget_id = field_ref(manager, "Next Controller")
            .filter(|target| *target >= 0)
            .map(|target| target as usize);
        let mut controlled_targets = BTreeSet::new();

        for sequence_id in sequence_ids {
            let sequence_id = sequence_id as usize;
            let Some(sequence) = nif.get_block(sequence_id) else {
                continue;
            };
            if sequence.type_name != "NiControllerSequence" {
                continue;
            }
            let update_manager = sequence.get_field("Manager").is_some()
                && field_ref(sequence, "Manager") != Some(manager_id as i32);
            let update_accum_root = manager_target_name.as_ref().is_some_and(|target_name| {
                string_field(sequence, "Accum Root Name").as_deref() != Some(target_name)
            });
            let entries = value_array(sequence.get_field("Controlled Blocks"));
            let old_len = entries.len();
            let mut valid = entries
                .into_iter()
                .filter_map(|entry| {
                    let target = fo76_controlled_block_target(&entry, &names)?;
                    controlled_targets.insert(target);
                    Some((target, entry))
                })
                .collect::<Vec<_>>();
            invalid_entries += old_len - valid.len();
            let old_order = valid.iter().map(|(target, _)| *target).collect::<Vec<_>>();
            valid.sort_by_key(|(target, _)| *target);
            if old_order != valid.iter().map(|(target, _)| *target).collect::<Vec<_>>() {
                sorted_sequences += 1;
            }
            let entries = valid
                .into_iter()
                .map(|(_, entry)| entry)
                .collect::<Vec<_>>();
            let sequence = &mut nif.blocks[sequence_id];
            if update_manager {
                sequence.set_field("Manager", NifValue::Ref(manager_id as i32));
                manager_links += 1;
            }
            if update_accum_root {
                sequence.set_field(
                    "Accum Root Name",
                    NifValue::String(manager_target_name.clone().unwrap_or_default()),
                );
                accum_roots += 1;
            }
            sequence.set_field(
                "Num Controlled Blocks",
                NifValue::UInt(entries.len() as u64),
            );
            sequence.set_field("Controlled Blocks", NifValue::Array(entries));
        }

        let root_controlled = controlled_targets.remove(&0);
        let target_ids = controlled_targets.into_iter().collect::<Vec<_>>();
        let objects = target_ids
            .iter()
            .filter_map(|target| {
                let target_block = nif.get_block(*target)?;
                let name = string_field(target_block, "Name")?;
                Some(NifValue::Struct(IndexMap::from([
                    ("Name".to_string(), NifValue::String(name)),
                    ("AV Object".to_string(), NifValue::Ref(*target as i32)),
                ])))
            })
            .collect::<Vec<_>>();
        let palette_id = palette_id
            .filter(|palette_id| {
                nif.get_block(*palette_id)
                    .is_some_and(|palette| palette.type_name == "NiDefaultAVObjectPalette")
            })
            .or_else(|| {
                (!target_ids.is_empty()).then(|| {
                    let palette_id = nif.add_block("NiDefaultAVObjectPalette", None);
                    nif.blocks[manager_id]
                        .set_field("Object Palette", NifValue::Ref(palette_id as i32));
                    palette_id
                })
            });
        if let Some(palette_id) = palette_id {
            let palette_differs = nif
                .get_block(palette_id)
                .and_then(|palette| palette.get_field("Objs"))
                != Some(&NifValue::Array(objects.clone()));
            if palette_differs && let Some(palette) = nif.blocks.get_mut(palette_id) {
                palette.set_field("Num Objs", NifValue::UInt(objects.len() as u64));
                palette.set_field("Objs", NifValue::Array(objects));
                palettes += 1;
            }
        }

        if let Some(multitarget_id) = multitarget_id
            && nif
                .get_block(multitarget_id)
                .is_some_and(|block| block.type_name == "NiMultiTargetTransformController")
        {
            let current = nif
                .get_block(multitarget_id)
                .and_then(|block| block.get_field("Extra Targets"))
                .map(|value| ref_array(Some(value)))
                .unwrap_or_default();
            if current.iter().any(|target| *target < 0)
                && current
                    .iter()
                    .filter_map(|target| usize::try_from(*target).ok())
                    .collect::<BTreeSet<_>>()
                    == target_ids.iter().copied().collect::<BTreeSet<_>>()
            {
                continue;
            }
            let targets = crate::validation::extra_target_list(root_controlled, &target_ids);
            let differs = nif
                .get_block(multitarget_id)
                .and_then(|block| block.get_field("Extra Targets"))
                != Some(&NifValue::Array(targets.clone()));
            if differs && let Some(multitarget) = nif.blocks.get_mut(multitarget_id) {
                multitarget.set_field("Num Extra Targets", NifValue::UInt(targets.len() as u64));
                multitarget.set_field("Extra Targets", NifValue::Array(targets));
                extra_targets += 1;
            }
        }
    }

    if invalid_entries > 0 {
        let reachable_after = reachable_block_ids_excluding(nif, &HashSet::new());
        let newly_unreachable = reachable_before
            .expect("invalid controller entries require a controller manager")
            .difference(&reachable_after)
            .copied()
            .collect::<HashSet<_>>();
        remove_blocks(nif, newly_unreachable);
    }

    let total = target_repairs.len()
        + manager_links
        + invalid_entries
        + sorted_sequences
        + accum_roots
        + palettes
        + extra_targets;
    if total > 0 {
        report.changes.push(format!(
            "Animation contract: targets={} manager-links={manager_links} invalid-blocks={invalid_entries} sorted={sorted_sequences} accumulation-roots={accum_roots} palettes={palettes} extra-targets={extra_targets}",
            target_repairs.len()
        ));
    }
}

fn fo76_controlled_block_target(entry: &NifValue, names: &HashMap<String, usize>) -> Option<usize> {
    let NifValue::Struct(fields) = entry else {
        return None;
    };
    fields
        .get("Node Name")
        .and_then(nif_value_string)
        .filter(|name| !name.is_empty())
        .and_then(|name| names.get(name).copied())
}

/// Parses a `BSValueNode` name `AddOnNode[whitespace]<digits>[@…]` into `(index, digit_substring)`; the digit substring
/// keeps the original zero-padding (`"AddOnNode078@#0"` -> `(78, "078")`). `None` when the name isn't an addon node.
fn addon_node_index(name: &str) -> Option<(i64, &str)> {
    crate::validation::parse_addon_node_index(name)
}

fn normalized_addon_node_name(name: &str, digits: &str) -> String {
    let rest = name
        .get("addonnode".len()..)
        .unwrap_or_default()
        .trim_start();
    let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    format!("AddOnNode{digits}{}", &rest[digit_len..])
}

fn copy_file(src: &Path, dst: &Path) -> Result<(), std::io::Error> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    source_vfs::copy(src, dst)?;
    Ok(())
}

fn has_nif_header(path: &Path) -> Result<bool, std::io::Error> {
    use std::io::Read;

    const PREFIX_BYTES: u64 = b"NetImmerse File Format".len() as u64;
    let mut bytes = Vec::with_capacity(PREFIX_BYTES as usize);
    source_vfs::open(path)?
        .take(PREFIX_BYTES)
        .read_to_end(&mut bytes)?;
    Ok(recognized_nif_header(&bytes))
}

fn recognized_nif_header(bytes: &[u8]) -> bool {
    bytes.starts_with(b"Gamebryo File Format") || bytes.starts_with(b"NetImmerse File Format")
}

fn normalize_game(game: &str) -> String {
    game.trim().to_ascii_lowercase().replace('-', "")
}

fn normalize_weapon_role(role: &str) -> &str {
    match role.trim().to_ascii_lowercase().as_str() {
        "melee" => "melee",
        "gun" => "gun",
        _ => "",
    }
}

fn retarget_header(nif: &mut NifFile, target_game: &str, report: &mut ConvertFileReport) {
    let target_header = NifFile::new(target_game).header;
    if nif.header.bs_version != target_header.bs_version {
        report.changes.push(format!(
            "BS version: {} -> {}",
            nif.header.bs_version, target_header.bs_version
        ));
        nif.header.bs_version = target_header.bs_version;
    }
    if nif.header.user_version != target_header.user_version {
        report.changes.push(format!(
            "User version: {} -> {}",
            nif.header.user_version, target_header.user_version
        ));
        nif.header.user_version = target_header.user_version;
    }
    if nif.header.version != target_header.version {
        report.changes.push(format!(
            "NIF version: {}.{}.{}.{} -> {}.{}.{}.{}",
            nif.header.version.0,
            nif.header.version.1,
            nif.header.version.2,
            nif.header.version.3,
            target_header.version.0,
            target_header.version.1,
            target_header.version.2,
            target_header.version.3
        ));
        nif.header.version = target_header.version;
    }
    nif.header.version_packed = target_header.version_packed;
    nif.header.header_string = target_header.header_string;
}

/// The writer drops absent fields, so a field older formats lack would leave the block short and desync every later block in
/// FO4's reader. A block with a remainder is one the loader kept as raw bytes.
fn complete_blocks_for_header(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut filled: BTreeMap<(String, &str), usize> = BTreeMap::new();
    for block in nif.blocks.iter_mut().filter(|block| block.remainder.is_empty()) {
        for field in crate::io::writer::fill_absent_fields(block, &nif.header, &crate::schema::SCHEMA) {
            *filled.entry((block.type_name.clone(), field)).or_default() += 1;
        }
    }
    if !filled.is_empty() {
        let detail = filled.iter().map(|((block, field), count)| format!("{block}.{field} x{count}")).collect::<Vec<_>>().join(", ");
        report.changes.push(format!("Fields the source format lacks, at their default: {detail}"));
    }
}

/// FO76 ships a model whose vertices are larger than their flags describe, without a valid position or bounds. Written on, the
/// block has another size than FO4 reads.
fn clear_fo76_shapes_with_broken_vertices(nif: &mut NifFile, report: &mut ConvertFileReport) {
    for block in &mut nif.blocks {
        let desc = value_u64(block.get_field("Vertex Desc")).unwrap_or(0);
        let described = RawVertexLayout { sse: false, attributes: desc >> 44 }.stride();
        if !is_bs_geometry_shape(block) || !shape_has_inline_geometry(block) || (desc & 0xF) as usize * 4 == described {
            continue;
        }
        clear_shape_geometry_counts(block);
        block.set_field("Vertex Data", NifValue::Array(Vec::new()));
        block.set_field("Triangles", NifValue::Array(Vec::new()));
        block.remainder.clear();
        report.warnings.push(format!("Shape block {} has broken vertices in Fallout 76 and stays empty", block.block_id));
    }
}

fn strip_fo76_position_data(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let all_position_ids: HashSet<usize> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSPositionData")
        .map(|block| block.block_id)
        .collect();
    let preserve_shape_ids = particle_emitter_shape_ids(nif);
    let preserve_ids = position_data_refs_for_shapes(nif, &preserve_shape_ids, &all_position_ids);
    let remove_ids: HashSet<usize> = all_position_ids
        .difference(&preserve_ids)
        .copied()
        .collect();
    if remove_ids.is_empty() {
        if !preserve_ids.is_empty() {
            report.changes.push(format!(
                "Preserved {} FO76 BSPositionData block(s) referenced by particle emitter mesh(es)",
                preserve_ids.len()
            ));
        }
        return;
    }

    let mut detached_refs = 0usize;
    let mut detached_shape_ids: HashSet<usize> = HashSet::new();
    for block in nif.blocks.iter_mut() {
        let Some(NifValue::Array(extra_refs)) = block.get_field("Extra Data List") else {
            continue;
        };
        let mut filtered: Vec<NifValue> = Vec::with_capacity(extra_refs.len());
        for value in extra_refs {
            match value {
                NifValue::Ref(id) if *id >= 0 && remove_ids.contains(&(*id as usize)) => {
                    detached_refs += 1;
                }
                _ => filtered.push(value.clone()),
            }
        }
        if filtered.len() != extra_refs.len() {
            if is_bs_geometry_shape(block) {
                detached_shape_ids.insert(block.block_id);
            }
            block.set_field("Num Extra Data List", NifValue::UInt(filtered.len() as u64));
            block.set_field("Extra Data List", NifValue::Array(filtered));
        }
    }

    let mut cleared_shapes = 0usize;
    for block in nif.blocks.iter_mut() {
        if !detached_shape_ids.contains(&block.block_id) || shape_has_inline_geometry(block) {
            continue;
        }
        clear_shape_geometry_counts(block);
        cleared_shapes += 1;
    }

    let mut sorted_remove_ids: Vec<usize> = remove_ids.iter().copied().collect();
    sorted_remove_ids.sort_unstable();
    remove_blocks(nif, remove_ids);
    report.changes.push(format!(
        "Removed {} FO76 BSPositionData block(s) from FO4 NIF output",
        sorted_remove_ids.len()
    ));
    if detached_refs > sorted_remove_ids.len() {
        report.warnings.push(format!(
            "Removed {detached_refs} BSPositionData extra-data reference(s)"
        ));
    }
    if cleared_shapes > 0 {
        report.changes.push(format!(
            "Cleared geometry counts on {cleared_shapes} FO76 position-data shape(s)"
        ));
    }
    if !preserve_ids.is_empty() {
        report.changes.push(format!(
            "Preserved {} FO76 BSPositionData block(s) referenced by particle emitter mesh(es)",
            preserve_ids.len()
        ));
    }
}

fn particle_emitter_shape_ids(nif: &NifFile) -> HashSet<usize> {
    let mut ids = HashSet::new();
    for block in &nif.blocks {
        if block.type_name != "NiPSysMeshEmitter" {
            continue;
        }
        let Some(NifValue::Array(meshes)) = block.get_field("Emitter Meshes") else {
            continue;
        };
        for value in meshes {
            if let NifValue::Ref(id) = value {
                if *id >= 0 {
                    ids.insert(*id as usize);
                }
            }
        }
    }
    ids
}

fn position_data_refs_for_shapes(
    nif: &NifFile,
    shape_ids: &HashSet<usize>,
    position_ids: &HashSet<usize>,
) -> HashSet<usize> {
    let mut ids = HashSet::new();
    for shape_id in shape_ids {
        let Some(shape) = nif.get_block(*shape_id) else {
            continue;
        };
        let Some(NifValue::Array(extra_refs)) = shape.get_field("Extra Data List") else {
            continue;
        };
        for value in extra_refs {
            if let NifValue::Ref(id) = value {
                if *id >= 0 && position_ids.contains(&(*id as usize)) {
                    ids.insert(*id as usize);
                }
            }
        }
    }
    ids
}

fn is_bs_geometry_shape(block: &NifBlock) -> bool {
    matches!(
        block.type_name.as_str(),
        "BSTriShape" | "BSSubIndexTriShape" | "BSDynamicTriShape" | "BSMeshLODTriShape"
    )
}

fn prune_fo76_temp_ground_decal_shapes(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let shape_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| is_bs_geometry_shape(block))
        .filter(|shape| shape_uses_material(nif, shape, is_fo76_temp_ground_decal_material))
        .map(|shape| shape.block_id)
        .collect();
    if shape_ids.is_empty() {
        return;
    }

    let ref_counts = block_ref_counts(nif);
    let mut remove_ids: HashSet<usize> = shape_ids.iter().copied().collect();
    let mut shape_names = Vec::new();
    for shape_id in &shape_ids {
        let Some(shape) = nif.get_block(*shape_id) else {
            continue;
        };
        if let Some(name) = string_field(shape, "Name") {
            shape_names.push(name);
        }
        for property_id in shape_property_refs(shape) {
            if ref_counts.get(&property_id).copied().unwrap_or_default() <= 1 {
                remove_ids.insert(property_id);
                if let Some(texture_set_id) = shader_texture_set_ref(nif, property_id) {
                    if ref_counts.get(&texture_set_id).copied().unwrap_or_default() <= 1 {
                        remove_ids.insert(texture_set_id);
                    }
                }
            }
        }
    }

    detach_child_refs(nif, &remove_ids);
    let removed_shapes = shape_ids.len();
    remove_blocks(nif, remove_ids);
    if shape_names.is_empty() {
        report.changes.push(format!(
            "Pruned {removed_shapes} FO76 temp ground decal BSTriShape(s)"
        ));
    } else {
        report.changes.push(format!(
            "Pruned {removed_shapes} FO76 temp ground decal BSTriShape(s): {}",
            shape_names.join(", ")
        ));
    }
}

fn prune_fo76_flatwoods_skeleton_hand_helpers(nif: &mut NifFile, report: &mut ConvertFileReport) {
    if !matches!(
        nif.blocks.first().and_then(|block| string_field(block, "Name")),
        Some(name) if name == "FlatwoodsMonsterExportRoot"
    ) {
        return;
    }

    let shape_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| is_bs_geometry_shape(block))
        .filter(|shape| !shape_has_skin(shape))
        .filter(|shape| field_ref(shape, "Collision Object").map_or(true, |id| id < 0))
        .filter(|shape| {
            matches!(
                string_field(shape, "Name").as_deref(),
                Some("R_Hand:0" | "R_Hand:1")
            )
        })
        .map(|shape| shape.block_id)
        .collect();
    if shape_ids.is_empty() {
        return;
    }

    let ref_counts = block_ref_counts(nif);
    let mut remove_ids = HashSet::new();
    let mut shape_names = Vec::new();
    for shape_id in &shape_ids {
        if let Some(shape) = nif.get_block(*shape_id) {
            if let Some(name) = string_field(shape, "Name") {
                shape_names.push(name);
            }
            for property_id in shape_property_refs(shape) {
                if ref_counts.get(&property_id).copied().unwrap_or_default() <= 2 {
                    collect_exclusive_ref_subtree(nif, property_id, &ref_counts, &mut remove_ids);
                }
            }
        }
        remove_ids.insert(*shape_id);
    }

    detach_child_refs(nif, &remove_ids);
    remove_blocks(nif, remove_ids);
    report.changes.push(format!(
        "Pruned {} Flatwoods skeleton hand helper shape(s): {}",
        shape_ids.len(),
        shape_names.join(", ")
    ));
}

fn collect_exclusive_ref_subtree(
    nif: &NifFile,
    block_id: usize,
    ref_counts: &HashMap<usize, usize>,
    out: &mut HashSet<usize>,
) {
    if !out.insert(block_id) {
        return;
    }

    let Some(block) = nif.get_block(block_id) else {
        return;
    };
    let mut refs = Vec::new();
    for value in block.fields.values() {
        collect_value_refs(value, &mut refs);
    }
    for ref_id in refs {
        if ref_counts.get(&ref_id).copied().unwrap_or_default() <= 1 {
            collect_exclusive_ref_subtree(nif, ref_id, ref_counts, out);
        }
    }
}

fn collect_value_refs(value: &NifValue, out: &mut Vec<usize>) {
    match value {
        NifValue::Ref(id) if *id >= 0 => out.push(*id as usize),
        NifValue::Array(values) => {
            for value in values {
                collect_value_refs(value, out);
            }
        }
        NifValue::Struct(fields) => {
            for value in fields.values() {
                collect_value_refs(value, out);
            }
        }
        _ => {}
    }
}

fn shape_uses_material(nif: &NifFile, shape: &NifBlock, predicate: impl Fn(&str) -> bool) -> bool {
    shape_property_refs(shape).into_iter().any(|property_id| {
        let Some(shader) = nif.get_block(property_id) else {
            return false;
        };
        if !matches!(
            shader.type_name.as_str(),
            "BSLightingShaderProperty" | "BSEffectShaderProperty"
        ) {
            return false;
        }
        string_field(shader, "Name").is_some_and(|name| predicate(&name))
    })
}

fn shape_property_refs(shape: &NifBlock) -> Vec<usize> {
    let mut ids = Vec::new();
    for field in ["Shader Property", "Alpha Property"] {
        if let Some(id) = field_ref(shape, field).filter(|id| *id >= 0) {
            ids.push(id as usize);
        }
    }
    for id in ref_array(shape.get_field("Properties")) {
        if id >= 0 {
            ids.push(id as usize);
        }
    }
    ids
}

fn shader_texture_set_ref(nif: &NifFile, shader_id: usize) -> Option<usize> {
    let shader = nif.get_block(shader_id)?;
    if shader.type_name != "BSLightingShaderProperty" {
        return None;
    }
    field_ref(shader, "Texture Set")
        .filter(|id| *id >= 0)
        .map(|id| id as usize)
}

fn is_fo76_temp_ground_decal_material(path: &str) -> bool {
    canonical_material_path(path)
        .to_ascii_lowercase()
        .replace('/', "\\")
        == FO76_TEMP_GROUND_DECAL_MATERIAL
}

fn block_ref_counts(nif: &NifFile) -> HashMap<usize, usize> {
    let schema = &*crate::schema::SCHEMA;
    let mut counts = HashMap::new();
    for block in &nif.blocks {
        for id in block.get_refs(schema) {
            if id >= 0 {
                *counts.entry(id as usize).or_insert(0) += 1;
            }
        }
    }
    counts
}

fn detach_child_refs(nif: &mut NifFile, remove_ids: &HashSet<usize>) {
    for block in nif.blocks.iter_mut() {
        let Some(NifValue::Array(children)) = block.get_field("Children").cloned() else {
            continue;
        };
        let original_len = children.len();
        let filtered: Vec<NifValue> = children
            .into_iter()
            .filter(|value| {
                match value_ref(Some(value)).and_then(|id| (id >= 0).then_some(id as usize)) {
                    Some(id) => !remove_ids.contains(&id),
                    None => true,
                }
            })
            .collect();
        if filtered.len() != original_len {
            block.set_field("Num Children", NifValue::UInt(filtered.len() as u64));
            block.set_field("Children", NifValue::Array(filtered));
        }
    }
}

/// A Gamebryo shape with no shader property (only a NiMaterialProperty) converts to a shaderless BSTriShape. FO4 draws
/// nothing for it, and BSMeshCombiner reads `shaderProperty->material` unchecked, so a reference that merges the part
/// crashes as it loads.
fn drop_shaderless_legacy_shapes(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let count = drop_shaderless_shapes(nif);
    if count > 0 {
        report.changes.push(format!(
            "Legacy shaderless shapes: removed {count} shape(s) FO4 cannot draw or merge"
        ));
    }
}

/// Skinned shapes stay: the mesh combiner never merges them, and creature body segmentation must find every source skin.
pub fn drop_shaderless_shapes(nif: &mut NifFile) -> usize {
    let emitter_meshes = particle_emitter_shape_ids(nif);
    let doomed: HashSet<usize> = nif
        .blocks
        .iter()
        .filter(|block| {
            is_bs_geometry_shape(block)
                && !shape_has_skin(block)
                && field_ref(block, "Shader Property").unwrap_or(-1) < 0
                && field_ref(block, "Collision Object").unwrap_or(-1) < 0
                && field_ref(block, "Controller").unwrap_or(-1) < 0
                && !emitter_meshes.contains(&block.block_id)
        })
        .map(|block| block.block_id)
        .collect();
    let count = doomed.len();
    if count > 0 {
        detach_child_refs(nif, &doomed);
        detach_animation_refs(nif, &doomed);
        remove_blocks(nif, doomed);
    }
    count
}

/// Vanilla FO4 never lists a node in an animation palette, a transform controller's targets or a
/// sequence that is not in the file: drop what pointed at the removed blocks.
fn detach_animation_refs(nif: &mut NifFile, remove_ids: &HashSet<usize>) {
    let points_at_removed = |value: Option<&NifValue>| {
        value_ref(value).is_some_and(|id| id >= 0 && remove_ids.contains(&(id as usize)))
    };
    let mut dead_names: HashSet<String> = HashSet::new();
    for block in nif.blocks.iter_mut() {
        match block.type_name.as_str() {
            "NiDefaultAVObjectPalette" => {
                let Some(NifValue::Array(entries)) = block.get_field("Objs").cloned() else {
                    continue;
                };
                let (dead, kept): (Vec<_>, Vec<_>) = entries.into_iter().partition(|entry| {
                    matches!(entry, NifValue::Struct(fields) if points_at_removed(fields.get("AV Object")))
                });
                for entry in &dead {
                    if let NifValue::Struct(fields) = entry
                        && let Some(NifValue::String(name)) = fields.get("Name")
                    {
                        dead_names.insert(name.clone());
                    }
                }
                if !dead.is_empty() {
                    block.set_field("Num Objs", NifValue::UInt(kept.len() as u64));
                    block.set_field("Objs", NifValue::Array(kept));
                }
            }
            "NiMultiTargetTransformController" => {
                let Some(NifValue::Array(targets)) = block.get_field("Extra Targets").cloned()
                else {
                    continue;
                };
                let kept: Vec<NifValue> = targets
                    .iter()
                    .filter(|target| !points_at_removed(Some(target)))
                    .cloned()
                    .collect();
                if kept.len() != targets.len() {
                    block.set_field("Num Extra Targets", NifValue::UInt(kept.len() as u64));
                    block.set_field("Extra Targets", NifValue::Array(kept));
                }
            }
            _ => {}
        }
    }
    if dead_names.is_empty() {
        return;
    }
    for block in nif.blocks.iter_mut() {
        if block.type_name != "NiControllerSequence" {
            continue;
        }
        let Some(NifValue::Array(links)) = block.get_field("Controlled Blocks").cloned() else {
            continue;
        };
        let kept: Vec<NifValue> = links
            .iter()
            .filter(|link| {
                !matches!(link, NifValue::Struct(fields)
                    if matches!(fields.get("Node Name"), Some(NifValue::String(name)) if dead_names.contains(name)))
            })
            .cloned()
            .collect();
        if kept.len() != links.len() {
            block.set_field("Num Controlled Blocks", NifValue::UInt(kept.len() as u64));
            block.set_field("Controlled Blocks", NifValue::Array(kept));
        }
    }
}

fn shape_has_inline_geometry(block: &NifBlock) -> bool {
    [
        "Vertex Data",
        "Triangles",
        "Particle Vertices",
        "Particle Normals",
        "Particle Triangles",
    ]
    .iter()
    .any(|field| match block.get_field(field) {
        Some(NifValue::Array(values)) => !values.is_empty(),
        Some(NifValue::Bytes(raw)) => !raw.is_empty(),
        _ => false,
    })
}

fn clear_shape_geometry_counts(block: &mut NifBlock) {
    block.set_field("Vertex Desc", NifValue::UInt(0));
    block.set_field("Num Triangles", NifValue::UInt(0));
    block.set_field("Num Vertices", NifValue::UInt(0));
    block.set_field("Data Size", NifValue::UInt(0));
}

/// NiAVObject bit 0, "Hidden": mesh-emitter shapes and editor markers carry it; a converted block without it renders.
fn hidden_flag(block: &NifBlock) -> u64 {
    value_u64(block.get_field("Flags")).unwrap_or(0) & 1
}

fn strips_to_tri_shape(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let strip_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "NiTriStrips")
        .map(|block| block.block_id)
        .collect();
    if strip_ids.is_empty() {
        return;
    }

    let mut remove: HashSet<usize> = HashSet::new();
    let mut replaced: HashMap<i32, i32> = HashMap::new();
    let mut converted = 0usize;
    for strip_id in strip_ids {
        let Some(strip) = nif.get_block(strip_id) else {
            continue;
        };
        let Some(data_ref) = field_ref(strip, "Data").filter(|id| *id >= 0) else {
            report
                .warnings
                .push(format!("NiTriStrips block {strip_id}: missing Data ref"));
            continue;
        };
        let Some(data) = nif.get_block(data_ref as usize) else {
            report.warnings.push(format!(
                "NiTriStrips block {strip_id}: invalid Data ref {data_ref}"
            ));
            continue;
        };
        if data.type_name != "NiTriStripsData" {
            report.warnings.push(format!(
                "NiTriStrips block {strip_id}: Data ref {data_ref} is {}",
                data.type_name
            ));
            continue;
        }

        let triangles = strips_data_triangles(data);
        let vertex_data = build_vertex_data(data);
        let has_vertex_colors = vertex_data.iter().any(|value| match value {
            NifValue::Struct(fields) => fields.contains_key("Vertex Colors"),
            _ => false,
        });

        let mut shader_ref = -1;
        let mut alpha_ref = -1;
        for prop_ref in ref_array(strip.get_field("Properties")) {
            let Some(prop) = nif.get_block(prop_ref as usize) else {
                continue;
            };
            match prop.type_name.as_str() {
                "NiAlphaProperty" => alpha_ref = prop_ref,
                "TallGrassShaderProperty"
                | "BSShaderPPLightingProperty"
                | "BSShaderNoLightingProperty"
                | "BSLightingShaderProperty"
                | "BSEffectShaderProperty"
                | "Lighting30ShaderProperty" => shader_ref = prop_ref,
                "NiStencilProperty" => {
                    remove.insert(prop.block_id);
                }
                _ => {}
            }
        }

        let mut fields = IndexMap::new();
        fields.insert("Name".to_string(), cloned_field(strip, "Name"));
        fields.insert("Controller".to_string(), cloned_field(strip, "Controller"));
        fields.insert("Flags".to_string(), NifValue::UInt(14 | hidden_flag(strip)));
        fields.insert(
            "Translation".to_string(),
            cloned_field(strip, "Translation"),
        );
        fields.insert("Rotation".to_string(), cloned_field(strip, "Rotation"));
        fields.insert(
            "Scale".to_string(),
            strip
                .get_field("Scale")
                .cloned()
                .unwrap_or(NifValue::Float(1.0)),
        );
        fields.insert(
            "Collision Object".to_string(),
            strip
                .get_field("Collision Object")
                .cloned()
                .unwrap_or(NifValue::Ref(-1)),
        );
        fields.insert(
            "Bounding Sphere".to_string(),
            cloned_field(data, "Bounding Sphere"),
        );
        fields.insert(
            "Skin".to_string(),
            strip
                .get_field("Skin Instance")
                .or_else(|| strip.get_field("Skin"))
                .cloned()
                .unwrap_or(NifValue::Ref(-1)),
        );
        fields.insert("Shader Property".to_string(), NifValue::Ref(shader_ref));
        fields.insert("Alpha Property".to_string(), NifValue::Ref(alpha_ref));
        fields.insert(
            "Vertex Desc".to_string(),
            NifValue::Int(vertex_desc(has_vertex_colors)),
        );
        fields.insert(
            "Num Triangles".to_string(),
            NifValue::UInt(triangles.len() as u64),
        );
        fields.insert(
            "Num Vertices".to_string(),
            NifValue::UInt(vertex_data.len() as u64),
        );
        fields.insert("Vertex Data".to_string(), NifValue::Array(vertex_data));
        fields.insert("Triangles".to_string(), NifValue::Array(triangles));

        let new_shape_id = nif.add_block("BSTriShape", Some(fields));
        replaced.insert(strip_id as i32, new_shape_id as i32);
        remove.insert(strip_id);
        remove.insert(data_ref as usize);
        converted += 1;
    }

    // One walk for all of them: a walk per strip took minutes on a model with thousands of strips. No strip refers to another
    // and a new shape's id is never a strip's, so replacement order does not matter.
    replace_block_refs(nif, &replaced);
    remove_blocks(nif, remove);
    if converted > 0 {
        report.changes.push(format!(
            "NiTriStrips -> BSTriShape: converted {converted} shape(s)"
        ));
    }
}

fn vertex_desc(has_vertex_colors: bool) -> i64 {
    let stride = if has_vertex_colors { 6 } else { 5 };
    let mut flags = VF_VERTEX | VF_UVS | VF_NORMALS | VF_TANGENTS;
    let mut color_offset = 0;
    if has_vertex_colors {
        flags |= VF_VERTEX_COLORS;
        color_offset = 5;
    }
    stride | (2 << 8) | (3 << 16) | (4 << 20) | (color_offset << 24) | (flags << 44)
}

pub(crate) fn strips_data_triangles(data: &NifBlock) -> Vec<NifValue> {
    let items = value_slice(data.get_field("Points"));
    let mut triangles = Vec::new();
    if items.iter().all(|item| matches!(item, NifValue::Array(_))) {
        for strip in items {
            append_strip_triangles(value_slice(Some(strip)).iter().filter_map(value_usize), &mut triangles);
        }
    } else {
        let mut points = items.iter().filter_map(value_usize);
        for length in value_slice(data.get_field("Strip Lengths")).iter().filter_map(value_usize) {
            append_strip_triangles(points.by_ref().take(length), &mut triangles);
        }
    }
    triangles
}

fn append_strip_triangles(mut points: impl Iterator<Item = usize>, triangles: &mut Vec<NifValue>) {
    let (Some(mut a), Some(mut b)) = (points.next(), points.next()) else { return };
    for (index, c) in points.enumerate() {
        if a != b && b != c && a != c {
            let (v1, v2) = if index % 2 == 0 { (a, b) } else { (b, a) };
            triangles.push(triangle(v1 as i64, v2 as i64, c as i64));
        }
        (a, b) = (b, c);
    }
}

fn build_vertex_data(data: &NifBlock) -> Vec<NifValue> {
    let vertices = value_slice(data.get_field("Vertices"));
    let normals = value_slice(data.get_field("Normals"));
    let tangents = value_slice(data.get_field("Tangents"));
    let bitangents = value_slice(data.get_field("Bitangents"));
    let uvs = value_slice(value_slice(data.get_field("UV Sets")).first());
    let vertex_colors = value_slice(data.get_field("Vertex Colors"));

    let mut packed = Vec::new();
    for index in 0..vertices.len() {
        let bitangent = vec3_value(bitangents.get(index)).unwrap_or([0.0, 0.0, 0.0]);
        let mut entry = IndexMap::new();
        entry.insert(
            "Vertex".to_string(),
            NifValue::Vec3(vec3_value(vertices.get(index)).unwrap_or([0.0, 0.0, 0.0])),
        );
        entry.insert(
            "Bitangent X".to_string(),
            NifValue::Float(bitangent[0] as f64),
        );
        entry.insert(
            "UV".to_string(),
            tex_coord_value(uvs.get(index)).unwrap_or_else(|| tex_coord([0.0, 0.0])),
        );
        entry.insert(
            "Normal".to_string(),
            NifValue::Vec3(vec3_value(normals.get(index)).unwrap_or([0.0, 0.0, 1.0])),
        );
        entry.insert(
            "Bitangent Y".to_string(),
            NifValue::Float(bitangent[1] as f64),
        );
        entry.insert(
            "Tangent".to_string(),
            NifValue::Vec3(vec3_value(tangents.get(index)).unwrap_or([1.0, 0.0, 0.0])),
        );
        entry.insert(
            "Bitangent Z".to_string(),
            NifValue::Float(bitangent[2] as f64),
        );
        if let Some(color) = vertex_colors.get(index).and_then(color4_value) {
            entry.insert("Vertex Colors".to_string(), color);
        }
        packed.push(NifValue::Struct(entry));
    }
    packed
}

fn legacy_shader_to_lighting(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let direct_materials = pair_direct_materials(nif);
    let mut remap: HashMap<usize, usize> = HashMap::new();
    let mut remove: HashSet<usize> = HashSet::new();
    let mut converted_grass = 0usize;
    let mut converted_pp = 0usize;
    let mut converted_unlit = 0usize;

    let shader_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| {
            matches!(
                block.type_name.as_str(),
                "TallGrassShaderProperty"
                    | "BSShaderPPLightingProperty"
                    | "BSShaderNoLightingProperty"
            )
        })
        .map(|block| block.block_id)
        .collect();

    for shader_id in shader_ids {
        let Some(shader) = nif.get_block(shader_id).cloned() else {
            continue;
        };
        let material = stashed_legacy_material(&shader).or_else(|| {
            direct_materials
                .get(&shader.block_id)
                .and_then(|material_id| nif.get_block(*material_id))
                .cloned()
        });
        let new_id = match shader.type_name.as_str() {
            "TallGrassShaderProperty" => {
                converted_grass += 1;
                convert_tall_grass(nif, &shader)
            }
            "BSShaderPPLightingProperty" => {
                converted_pp += 1;
                let lighting_id = convert_pp_lighting(nif, &shader);
                if let (Some(material), Some(lighting)) =
                    (material.as_ref(), nif.blocks.get_mut(lighting_id))
                {
                    apply_material(lighting, material);
                }
                lighting_id
            }
            "BSShaderNoLightingProperty" => {
                converted_unlit += 1;
                convert_no_lighting_effect(
                    nif,
                    &shader,
                    material.as_ref(),
                    legacy_shader_uses_vertex_colors(nif, shader.block_id),
                )
            }
            _ => continue,
        };
        if shader.get_field(STASHED_LEGACY_DOUBLE_SIDED).is_some() {
            for field in ["Shader Flags 2", "Shader Flags 2:FO4"] {
                let flags = value_u64(nif.blocks[new_id].get_field(field)).unwrap_or(0) | SLSF2_DOUBLE_SIDED as u64;
                nif.blocks[new_id].set_field(field, NifValue::UInt(flags));
            }
        }
        remap.insert(shader_id, new_id);
        remove.insert(shader_id);
    }

    for block in nif.blocks.iter_mut() {
        if !matches!(
            block.type_name.as_str(),
            "BSTriShape" | "BSSubIndexTriShape"
        ) {
            continue;
        }
        let Some(shader_ref) = field_ref(block, "Shader Property") else {
            continue;
        };
        if let Some(new_ref) = remap.get(&(shader_ref as usize)) {
            block.set_field("Shader Property", NifValue::Ref(*new_ref as i32));
        }
    }

    let particle_bindings = nif
        .blocks
        .iter()
        .filter(|block| {
            matches!(
                block.type_name.as_str(),
                "NiParticleSystem" | "NiMeshParticleSystem" | "BSStripParticleSystem"
            )
        })
        .map(|block| {
            let properties = ref_array(block.get_field("Properties"));
            let shader = properties
                .iter()
                .find_map(|property| remap.get(&(*property as usize)).copied())
                .map(|id| id as i32)
                .unwrap_or(-1);
            let alpha = properties
                .iter()
                .find(|property| {
                    nif.get_block(**property as usize)
                        .is_some_and(|block| block.type_name == "NiAlphaProperty")
                })
                .copied()
                .unwrap_or(-1);
            (block.block_id, shader, alpha)
        })
        .collect::<Vec<_>>();
    for (block_id, shader, alpha) in particle_bindings {
        if let Some(block) = nif.blocks.get_mut(block_id) {
            block.set_field("Shader Property", NifValue::Ref(shader));
            block.set_field("Alpha Property", NifValue::Ref(alpha));
        }
    }

    for block in nif.blocks.iter() {
        if matches!(block.type_name.as_str(), "NiMaterialProperty" | "NiVertexColorProperty" | "NiSpecularProperty") {
            remove.insert(block.block_id);
        }
    }
    remove_blocks(nif, remove);

    if converted_grass > 0 || converted_pp > 0 || converted_unlit > 0 {
        report.changes.push(format!(
            "Legacy shader properties -> FO4 shaders: {converted_grass} grass + {converted_pp} pp-lighting + {converted_unlit} unlit-effect"
        ));
    }
}

/// FO4 multiplies vertex alpha into the alpha test whenever the vertex format carries colours. FO3/FNV lit shaders read it
/// only under their Vertex_Alpha flag, so stray authored alpha cuts planks out of alpha-tested statics.
fn opaque_unflagged_legacy_vertex_alpha(nif: &mut NifFile) {
    let ignores_alpha: HashSet<i32> = nif
        .blocks
        .iter()
        .filter(|block| {
            block.type_name == "BSShaderPPLightingProperty"
                && flag_names_to_bits(block.get_field("Shader Flags"), true) & SLSF1_VERTEX_ALPHA == 0
        })
        .map(|block| block.block_id as i32)
        .collect();
    if ignores_alpha.is_empty() {
        return;
    }
    for block in nif.blocks.iter_mut() {
        if !matches!(block.type_name.as_str(), "BSTriShape" | "BSSubIndexTriShape")
            || !field_ref(block, "Shader Property").is_some_and(|id| ignores_alpha.contains(&id))
        {
            continue;
        }
        if let Some(NifValue::Array(vertices)) = block.fields.get_mut("Vertex Data") {
            for vertex in vertices {
                if let NifValue::Struct(fields) = vertex
                    && let Some(NifValue::Color4(color)) = fields.get_mut("Vertex Colors")
                {
                    color[3] = 1.0;
                }
            }
        }
    }
}

const LEGACY_ADDITIVE_ALPHA_FLAGS: u64 = 4621;

/// FNV/FO3 blend muzzle flashes additively whatever their NIF says: most of their cards carry no NiAlphaProperty, and FO4
/// draws such a card as an opaque square.
fn blend_legacy_muzzle_flash_cards(nif: &mut NifFile, src: &Path, report: &mut ConvertFileReport) {
    let name = src.file_stem().map(|stem| stem.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if !["muzzleflash", "mflash", "muzflash"].iter().any(|tag| name.contains(tag)) {
        return;
    }
    let bare_cards: Vec<usize> = (0..nif.blocks.len())
        .filter(|&id| {
            let block = &nif.blocks[id];
            matches!(block.type_name.as_str(), "BSTriShape" | "BSSubIndexTriShape" | "NiParticleSystem" | "BSStripParticleSystem")
                && field_ref(block, "Alpha Property").is_some_and(|alpha| alpha < 0)
                && field_ref(block, "Shader Property")
                    .and_then(|shader| usize::try_from(shader).ok())
                    .and_then(|shader| nif.get_block(shader))
                    .is_some_and(|shader| shader.type_name == "BSEffectShaderProperty")
        })
        .collect();
    if bare_cards.is_empty() {
        return;
    }
    let alpha = nif.add_block(
        "NiAlphaProperty",
        Some([("Flags".to_string(), NifValue::UInt(LEGACY_ADDITIVE_ALPHA_FLAGS)), ("Threshold".to_string(), NifValue::UInt(1))].into_iter().collect()),
    ) as i32;
    for card in &bare_cards {
        nif.blocks[*card].set_field("Alpha Property", NifValue::Ref(alpha));
    }
    report.changes.push(format!("Legacy muzzle flash: {} unblended card(s) blend additively", bare_cards.len()));
}

/// Gamebryo blended additive glows in gamma space and FO4 in linear HDR, so an additive glow's alpha-test rim shows as a
/// hard-edged disc. The threshold moves onto the alpha^2.2 curve; the texture's own falloff is the conversion stage's
/// `_fo4additive` copy. No greyscale-to-palette ramp: FO4 draws FO3's light beams as solid black and cyan sheets with one.
fn lower_legacy_additive_alpha_test_thresholds(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let is_additive = |alpha: Option<&NifBlock>| {
        alpha.filter(|block| block.type_name == "NiAlphaProperty").and_then(|block| value_u64(block.get_field("Flags")))
            .is_some_and(|flags| flags & 1 != 0 && (flags >> 5) & 0xF == 0)
    };
    let mut additive_shaders = HashSet::new();
    let mut other_shaders = HashSet::new();
    let mut alpha_users: HashMap<i32, Vec<i32>> = HashMap::new();
    for block in &nif.blocks {
        if !matches!(
            block.type_name.as_str(),
            "BSTriShape" | "BSSubIndexTriShape" | "NiParticleSystem" | "NiMeshParticleSystem" | "BSStripParticleSystem"
        ) {
            continue;
        }
        let Some(shader) = field_ref(block, "Shader Property").filter(|id| *id >= 0) else { continue };
        let alpha = field_ref(block, "Alpha Property").filter(|id| *id >= 0);
        if is_additive(alpha.and_then(|id| nif.get_block(id as usize))) {
            additive_shaders.insert(shader);
        } else {
            other_shaders.insert(shader);
        }
        if let Some(alpha) = alpha {
            alpha_users.entry(alpha).or_default().push(shader);
        }
    }
    let corrected: HashSet<i32> = additive_shaders
        .difference(&other_shaders)
        .copied()
        .filter(|id| {
            nif.get_block(*id as usize).is_some_and(|shader| {
                shader.type_name == "BSEffectShaderProperty"
                    && string_field(shader, "Source Texture").is_some_and(|path| !path.is_empty())
            })
        })
        .collect();
    let mut lowered = 0;
    for (alpha_id, shaders) in &alpha_users {
        if !shaders.iter().all(|shader| corrected.contains(shader)) {
            continue;
        }
        let Some(alpha) = nif.blocks.get_mut(*alpha_id as usize) else { continue };
        if let Some(threshold) = value_u64(alpha.get_field("Threshold")) {
            alpha.set_field("Threshold", NifValue::UInt(u64::from(legacy_alpha_to_linear(threshold as u8))));
            lowered += 1;
        }
    }
    if lowered > 0 {
        report.changes.push(format!("Legacy additive effects: {lowered} alpha-test threshold(s) on the gamma curve"));
    }
}

fn legacy_alpha_to_linear(alpha: u8) -> u8 {
    ((f32::from(alpha) / 255.0).powf(2.2) * 255.0).round() as u8
}

fn legacy_shader_uses_vertex_colors(nif: &NifFile, shader_id: usize) -> bool {
    nif.blocks
        .iter()
        .any(|block| match block.type_name.as_str() {
            "BSTriShape" | "BSSubIndexTriShape" => {
                field_ref(block, "Shader Property") == Some(shader_id as i32)
                    && value_u64(block.get_field("Vertex Desc"))
                        .is_some_and(|desc| desc & ((VF_VERTEX_COLORS as u64) << 44) != 0)
            }
            "NiParticleSystem" | "NiMeshParticleSystem" | "BSStripParticleSystem" => {
                if !ref_array(block.get_field("Properties")).contains(&(shader_id as i32)) {
                    return false;
                }
                field_ref(block, "Data")
                    .filter(|id| *id >= 0)
                    .and_then(|id| nif.get_block(id as usize))
                    .and_then(|data| data.get_field("Has Vertex Colors"))
                    .is_some_and(|value| match value {
                        NifValue::Bool(value) => *value,
                        value => value.as_i64() != 0,
                    })
            }
            _ => false,
        })
}

fn convert_no_lighting_effect(
    nif: &mut NifFile,
    block: &NifBlock,
    material: Option<&NifBlock>,
    uses_vertex_colors: bool,
) -> usize {
    let source_flags_1 = value_u64(block.get_field("Shader Flags"))
        .unwrap_or_else(|| flag_names_to_bits(block.get_field("Shader Flags"), true));
    let source_flags_2 = value_u64(block.get_field("Shader Flags 2"))
        .unwrap_or_else(|| flag_names_to_bits(block.get_field("Shader Flags 2"), false));
    let mut flags_1 = source_flags_1
        & (SLSF1_SPECULAR
            | SLSF1_SKINNED
            | SLSF1_VERTEX_ALPHA
            | (1 << 15)
            | SLSF1_HAIR
            | SLSF1_DECAL
            | SLSF1_DYNAMIC_DECAL
            | (1 << 29)
            | SLSF1_ZBUFFER_TEST);
    if source_flags_1 & (1 << 8) != 0 || legacy_flag_name_present(block, "Alpha_Texture") {
        flags_1 |= SLSF1_VERTEX_ALPHA;
    }
    let mut flags_2 =
        source_flags_2 & (SLSF2_ZBUFFER_WRITE as u64 | (1 << 3) | SLSF2_VERTEX_COLORS as u64);
    if uses_vertex_colors {
        flags_2 |= SLSF2_VERTEX_COLORS as u64;
    }

    let alpha = material
        .and_then(|material| value_f64(material.get_field("Alpha")))
        .unwrap_or(1.0) as f32;
    let mut fields = effect_shader_fields(
        string_field(block, "Name").unwrap_or_default(),
        block.get_field("Controller").cloned().unwrap_or(NifValue::Ref(-1)),
    );
    fields.insert("Shader Flags 1".to_string(), NifValue::UInt(flags_1));
    fields.insert("Shader Flags 1:FO4".to_string(), NifValue::UInt(flags_1));
    fields.insert("Shader Flags 2".to_string(), NifValue::UInt(flags_2));
    fields.insert("Shader Flags 2:FO4".to_string(), NifValue::UInt(flags_2));
    fields.insert("UV Offset".to_string(), legacy_uv(block, "UV Offset", [0.0, 0.0]));
    fields.insert("UV Scale".to_string(), legacy_uv(block, "UV Scale", [1.0, 1.0]));
    fields.insert(
        "Source Texture".to_string(),
        NifValue::String(string_field(block, "File Name").unwrap_or_default()),
    );
    fields.insert(
        "Texture Clamp Mode".to_string(),
        NifValue::UInt(value_u64(block.get_field("Texture Clamp Mode")).unwrap_or(3)),
    );
    fields.insert(
        "Falloff Start Angle".to_string(),
        NifValue::Float(value_f64(block.get_field("Falloff Start Angle")).unwrap_or(1.0)),
    );
    fields.insert(
        "Falloff Stop Angle".to_string(),
        NifValue::Float(value_f64(block.get_field("Falloff Stop Angle")).unwrap_or(1.0)),
    );
    fields.insert(
        "Falloff Start Opacity".to_string(),
        NifValue::Float(value_f64(block.get_field("Falloff Start Opacity")).unwrap_or(1.0)),
    );
    fields.insert(
        "Falloff Stop Opacity".to_string(),
        NifValue::Float(value_f64(block.get_field("Falloff Stop Opacity")).unwrap_or(0.0)),
    );
    let [red, green, blue, scale] = legacy_unlit_emissive(material);
    fields.insert("Base Color".to_string(), NifValue::Color4([red, green, blue, alpha]));
    fields.insert("Base Color Scale".to_string(), NifValue::Float(scale.into()));
    nif.add_block("BSEffectShaderProperty", Some(fields))
}

/// Every field of a FO4 `BSEffectShaderProperty`, in stream order, at its neutral value.
pub(crate) fn effect_shader_fields(name: String, controller: NifValue) -> IndexMap<String, NifValue> {
    IndexMap::from([
        ("Name".to_string(), NifValue::String(name)),
        ("Num Extra Data List".to_string(), NifValue::UInt(0)),
        ("Extra Data List".to_string(), NifValue::Array(Vec::new())),
        ("Controller".to_string(), controller),
        ("Shader Flags 1".to_string(), NifValue::UInt(0)),
        ("Shader Flags 1:FO4".to_string(), NifValue::UInt(0)),
        ("Shader Flags 2".to_string(), NifValue::UInt(0)),
        ("Shader Flags 2:FO4".to_string(), NifValue::UInt(0)),
        ("UV Offset".to_string(), tex_coord([0.0, 0.0])),
        ("UV Scale".to_string(), tex_coord([1.0, 1.0])),
        ("Source Texture".to_string(), NifValue::String(String::new())),
        ("Texture Clamp Mode".to_string(), NifValue::UInt(3)),
        ("Lighting Influence".to_string(), NifValue::UInt(255)),
        ("Env Map Min LOD".to_string(), NifValue::UInt(0)),
        ("Unused Byte".to_string(), NifValue::UInt(0)),
        ("Falloff Start Angle".to_string(), NifValue::Float(1.0)),
        ("Falloff Stop Angle".to_string(), NifValue::Float(1.0)),
        ("Falloff Start Opacity".to_string(), NifValue::Float(1.0)),
        ("Falloff Stop Opacity".to_string(), NifValue::Float(0.0)),
        ("Base Color".to_string(), NifValue::Color4([1.0; 4])),
        ("Base Color Scale".to_string(), NifValue::Float(1.0)),
        ("Soft Falloff Depth".to_string(), NifValue::Float(100.0)),
        ("Greyscale Texture".to_string(), NifValue::String(String::new())),
        ("Env Map Texture".to_string(), NifValue::String(String::new())),
        ("Normal Texture".to_string(), NifValue::String(String::new())),
        ("Env Mask Texture".to_string(), NifValue::String(String::new())),
        ("Environment Map Scale".to_string(), NifValue::Float(1.0)),
    ])
}

/// The brightest FO4 glow card gain: vanilla glows author Base Color Scale 0.3-2.
const LEGACY_UNLIT_GAIN_CEILING: f32 = 2.0;

/// `[r, g, b, scale]` of a NoLighting shape: `NiMaterialProperty` emissive is its colour and Emissive Mult its gain. Black
/// emissive means unauthored: FO4 keeps white at gain 1. FO4 renders in HDR where Gamebryo saturated, so a gain above the
/// ceiling dims the colour instead of the scale, and an emittance controller still animates the scale.
fn legacy_unlit_emissive(material: Option<&NifBlock>) -> [f32; 4] {
    let color = material.and_then(|material| match material.get_field("Emissive Color") {
        Some(NifValue::Color3(color)) => Some(*color),
        Some(NifValue::Struct(fields)) => Some(["r", "g", "b"].map(|channel| value_f64(fields.get(channel)).unwrap_or(0.0) as f32)),
        _ => None,
    });
    let mult = material.and_then(|material| value_f64(material.get_field("Emissive Mult"))).unwrap_or(1.0) as f32;
    match color.filter(|color| mult > 0.0 && color.iter().any(|channel| *channel > 0.0)) {
        Some(color) => {
            let dim = (LEGACY_UNLIT_GAIN_CEILING / mult).min(1.0);
            let [red, green, blue] = color.map(|channel| channel * dim);
            [red, green, blue, mult]
        }
        None => [1.0, 1.0, 1.0, 1.0],
    }
}

fn legacy_flag_name_present(block: &NifBlock, expected: &str) -> bool {
    let expected = expected.replace('_', "").to_ascii_lowercase();
    value_array(block.get_field("Shader Flags"))
        .iter()
        .filter_map(|value| match value {
            NifValue::String(value) => Some(value),
            _ => None,
        })
        .any(|value| value.replace('_', "").to_ascii_lowercase() == expected)
}

fn normalize_legacy_furniture_markers(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut converted = 0usize;
    for block in &mut nif.blocks {
        if block.type_name != "BSFurnitureMarker" {
            continue;
        }

        let legacy = crate::legacy_furniture::block_markers(block);
        let positions = crate::legacy_furniture::fo4_markers(&legacy)
            .into_iter()
            .map(|marker| {
                NifValue::Struct(IndexMap::from([
                    ("Offset".to_string(), NifValue::Vec3(marker.offset)),
                    ("Heading".to_string(), NifValue::Float(f64::from(marker.heading))),
                    ("Animation Type".to_string(), NifValue::UInt(marker.animation.into())),
                    ("Entry Properties".to_string(), NifValue::UInt(marker.entry.into())),
                ]))
            })
            .collect::<Vec<_>>();

        block.type_name = "BSFurnitureMarkerNode".to_string();
        block.set_field("Num Positions", NifValue::UInt(positions.len() as u64));
        block.set_field("Positions", NifValue::Array(positions));
        block.remainder.clear();
        converted += 1;
    }

    if converted > 0 {
        report.changes.push(format!(
            "Legacy furniture markers: converted {converted} BSFurnitureMarker block(s) to FO4 layout"
        ));
    }
}

// FO4's Actor::CollectPickNodes _strnicmp's every node name in an actor's 3D, skeleton add-ons included. A null name
// there is a CRT invalid-parameter fast-fail.
fn name_unnamed_av_objects(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut named = 0;
    for block in &mut nif.blocks {
        let unnamed = string_field(block, "Name").is_none_or(|name| name.is_empty());
        if unnamed && crate::schema::SCHEMA.is_subtype_of(&block.type_name, "NiAVObject") {
            let name = format!("{}:{}", block.type_name, block.block_id);
            block.set_field("Name", NifValue::String(name));
            named += 1;
        }
    }
    if named > 0 {
        report.changes.push(format!("Named {named} unnamed scene object(s) for FO4 actor pick-node scans"));
    }
}

/// A mod's animation entry may name no node: the game it was made for finds the node through the entry's controller. FO4 looks
/// it up by name and crashes without one, so the entry gets its node's name, or goes when nothing says which node it moves.
fn repair_nameless_sequence_entries(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let (mut named, mut dropped) = (0usize, 0usize);
    for id in 0..nif.blocks.len() {
        let Some(NifValue::Array(entries)) = nif.blocks[id].get_field("Controlled Blocks") else { continue };
        let nameless = |entry: &NifValue| !matches!(entry, NifValue::Struct(fields) if fields.get("Node Name").and_then(nif_value_string).is_some());
        if !entries.iter().any(nameless) {
            continue;
        }
        let mut kept = Vec::with_capacity(entries.len());
        for entry in entries {
            if !nameless(entry) {
                kept.push(entry.clone());
                continue;
            }
            let NifValue::Struct(fields) = entry else { continue };
            let Some(name) = value_ref(fields.get("Controller")).and_then(|controller| driven_node_name(nif, controller)) else {
                dropped += 1;
                continue;
            };
            let mut fields = fields.clone();
            fields.insert("Node Name".to_string(), NifValue::String(name));
            kept.push(NifValue::Struct(fields));
            named += 1;
        }
        nif.blocks[id].set_field("Num Controlled Blocks", NifValue::UInt(kept.len() as u64));
        nif.blocks[id].set_field("Controlled Blocks", NifValue::Array(kept));
    }
    if named + dropped > 0 {
        report.changes.push(format!("Animation entries that name no node: {named} got their node's name, {dropped} dropped"));
    }
}

fn driven_node_name(nif: &NifFile, controller: i32) -> Option<String> {
    let controller = usize::try_from(controller).ok().and_then(|id| nif.get_block(id))?;
    // Its target is only the first of the nodes it moves.
    if controller.type_name == "NiMultiTargetTransformController" {
        return None;
    }
    let target = field_ref(controller, "Target").and_then(|id| usize::try_from(id).ok()).and_then(|id| nif.get_block(id));
    target
        .filter(|target| crate::schema::SCHEMA.is_subtype_of(&target.type_name, "NiAVObject"))
        .and_then(|target| string_field(target, "Name"))
        // A material's controller targets the property, which is gone by now.
        .or_else(|| legacy_controller_shapes(controller).into_iter().next())
        .filter(|name| !name.is_empty())
}

/// FO4 hangs while drawing shapes that share one shader block; FNV and FO3 models may share one, particle systems included.
fn split_shared_shaders(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut taken = HashSet::new();
    let mut copies = 0usize;
    for id in 0..nif.blocks.len() {
        if !crate::schema::SCHEMA.is_subtype_of(&nif.blocks[id].type_name, "NiAVObject") {
            continue;
        }
        let Some(shader) = field_ref(&nif.blocks[id], "Shader Property").and_then(|shader| usize::try_from(shader).ok()) else { continue };
        if shader >= nif.blocks.len() || taken.insert(shader) {
            continue;
        }
        let copy = clone_nif_block(nif, shader);
        // A controller drives one shader only.
        nif.blocks[copy].set_field("Controller", NifValue::Ref(-1));
        nif.blocks[id].set_field("Shader Property", NifValue::Ref(copy as i32));
        copies += 1;
    }
    if copies > 0 {
        report.changes.push(format!("Shapes sharing a shader block: {copies} got their own"));
    }
}

fn normalize_legacy_particle_systems(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let particle_ids = nif
        .blocks
        .iter()
        .filter(|block| {
            matches!(
                block.type_name.as_str(),
                "NiParticleSystem" | "NiMeshParticleSystem" | "BSStripParticleSystem"
            )
        })
        .map(|block| block.block_id)
        .collect::<Vec<_>>();

    for particle_id in &particle_ids {
        let Some(source) = nif.get_block(*particle_id).cloned() else {
            continue;
        };
        let data_ref = field_ref(&source, "Data").unwrap_or(-1);
        let bounding_sphere = (data_ref >= 0)
            .then(|| nif.get_block(data_ref as usize))
            .flatten()
            .map(|data| cloned_field(data, "Bounding Sphere"))
            .unwrap_or_else(zero_bounding_sphere);
        let modifiers = ref_array(source.get_field("Modifiers"));
        let extra_data = ref_array(source.get_field("Extra Data List"));
        let mut fields = IndexMap::new();
        fields.insert(
            "Name".to_string(),
            NifValue::String(string_field(&source, "Name").unwrap_or_default()),
        );
        fields.insert(
            "Num Extra Data List".to_string(),
            NifValue::UInt(extra_data.len() as u64),
        );
        fields.insert(
            "Extra Data List".to_string(),
            NifValue::Array(extra_data.into_iter().map(NifValue::Ref).collect()),
        );
        fields.insert(
            "Controller".to_string(),
            NifValue::Ref(field_ref(&source, "Controller").unwrap_or(-1)),
        );
        fields.insert("Flags".to_string(), NifValue::UInt(14));
        fields.insert(
            "Translation".to_string(),
            source
                .get_field("Translation")
                .cloned()
                .unwrap_or(NifValue::Vec3([0.0, 0.0, 0.0])),
        );
        fields.insert(
            "Rotation".to_string(),
            source.get_field("Rotation").cloned().unwrap_or_else(|| {
                NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]])
            }),
        );
        fields.insert(
            "Scale".to_string(),
            NifValue::Float(value_f64(source.get_field("Scale")).unwrap_or(1.0)),
        );
        fields.insert(
            "Collision Object".to_string(),
            NifValue::Ref(field_ref(&source, "Collision Object").unwrap_or(-1)),
        );
        fields.insert("Bounding Sphere".to_string(), bounding_sphere);
        fields.insert("Skin".to_string(), NifValue::Ref(-1));
        fields.insert(
            "Shader Property".to_string(),
            NifValue::Ref(field_ref(&source, "Shader Property").unwrap_or(-1)),
        );
        fields.insert(
            "Alpha Property".to_string(),
            NifValue::Ref(field_ref(&source, "Alpha Property").unwrap_or(-1)),
        );
        fields.insert(
            "Vertex Desc".to_string(),
            NifValue::UInt(FO4_PARTICLE_VERTEX_DESC),
        );
        fields.insert("Far Begin".to_string(), NifValue::UInt(0));
        fields.insert("Far End".to_string(), NifValue::UInt(0));
        fields.insert("Near Begin".to_string(), NifValue::UInt(0));
        fields.insert("Near End".to_string(), NifValue::UInt(0));
        fields.insert("Data".to_string(), NifValue::Ref(data_ref));
        fields.insert(
            "World Space".to_string(),
            NifValue::UInt(value_u64(source.get_field("World Space")).unwrap_or(1)),
        );
        fields.insert(
            "Num Modifiers".to_string(),
            NifValue::UInt(modifiers.len() as u64),
        );
        fields.insert(
            "Modifiers".to_string(),
            NifValue::Array(modifiers.into_iter().map(NifValue::Ref).collect()),
        );
        if let Some(block) = nif.blocks.get_mut(*particle_id) {
            block.fields = fields;
            block.remainder.clear();
        }
    }

    let mut data_count = 0usize;
    for block in nif
        .blocks
        .iter_mut()
        .filter(|block| matches!(block.type_name.as_str(), "NiPSysData" | "NiMeshPSysData" | "BSStripPSysData"))
    {
        let subtexture_count = value_u64(block.get_field("Num Subtexture Offsets"))
            .unwrap_or_else(|| value_array(block.get_field("Subtexture Offsets")).len() as u64);
        // Pre-FO3 (Oblivion) data sizes per-particle arrays by Num Vertices. FO4 has BS Max Vertices and no arrays,
        // and its writer sizes them by any Num Vertices left behind, which shifts every later block FO4 reads (CTD).
        if let Some(count) = value_u64(block.get_field("Num Vertices")) {
            set_missing(block, "BS Max Vertices", NifValue::UInt(count));
        }
        for legacy in ["Num Vertices", "Vertices", "Normals", "Tangents", "Bitangents", "Vertex Colors", "UV Sets", "Data Flags"] {
            block.fields.shift_remove(legacy);
        }
        set_missing(block, "BS Data Flags", NifValue::UInt(0));
        set_missing(block, "Num Subtexture Offsets", NifValue::UInt(subtexture_count));
        set_missing(block, "Material CRC", NifValue::UInt(0));
        set_missing(
            block,
            "Has Texture Indices",
            NifValue::Bool(subtexture_count > 0),
        );
        set_missing(block, "Aspect Ratio", NifValue::Float(1.0));
        set_missing(block, "Aspect Flags", NifValue::UInt(0));
        set_missing(block, "Speed to Aspect Aspect 2", NifValue::Float(0.0));
        set_missing(block, "Speed to Aspect Speed 1", NifValue::Float(0.0));
        set_missing(block, "Speed to Aspect Speed 2", NifValue::Float(0.0));
        block.remainder.clear();
        data_count += 1;
    }

    if !particle_ids.is_empty() || data_count > 0 {
        report.changes.push(format!(
            "Legacy particles -> FO4 layout: {} system(s) + {data_count} data block(s)",
            particle_ids.len()
        ));
    }
}

fn zero_bounding_sphere() -> NifValue {
    NifValue::Struct(IndexMap::from([
        ("Center".to_string(), NifValue::Vec3([0.0, 0.0, 0.0])),
        ("Radius".to_string(), NifValue::Float(0.0)),
    ]))
}

fn mark_skinned_shape_shaders(nif: &mut NifFile) {
    let shader_ids = nif
        .blocks
        .iter()
        .filter(|block| {
            matches!(
                block.type_name.as_str(),
                "BSTriShape" | "BSSubIndexTriShape"
            ) && shape_has_skin(block)
        })
        .filter_map(|block| field_ref(block, "Shader Property").filter(|id| *id >= 0))
        .map(|id| id as usize)
        .collect::<HashSet<_>>();

    for shader_id in shader_ids {
        let Some(shader) = nif.blocks.get_mut(shader_id) else {
            continue;
        };
        if !matches!(
            shader.type_name.as_str(),
            "BSLightingShaderProperty" | "BSEffectShaderProperty"
        ) {
            continue;
        }
        let flags = flag_names_to_bits(
            shader
                .fields
                .get("Shader Flags 1:FO4")
                .or_else(|| shader.get_field("Shader Flags 1")),
            true,
        ) | 0x02;
        shader.set_field("Shader Flags 1", NifValue::UInt(flags));
        shader
            .fields
            .insert("Shader Flags 1:FO4".to_string(), NifValue::UInt(flags));
    }
}

pub(crate) fn clear_static_shape_skinned_shader_flags(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut shape_shader_ids = HashSet::new();
    let mut skinned_shape_shader_ids = HashSet::new();
    for block in &nif.blocks {
        if !is_bs_geometry_shape(block) {
            continue;
        }
        let Some(shader_id) = field_ref(block, "Shader Property").filter(|id| *id >= 0) else {
            continue;
        };
        let shader_id = shader_id as usize;
        shape_shader_ids.insert(shader_id);
        if shape_has_skin(block) {
            skinned_shape_shader_ids.insert(shader_id);
        }
    }

    let mut cleared = 0usize;
    for shader_id in shape_shader_ids
        .difference(&skinned_shape_shader_ids)
        .copied()
    {
        let Some(shader) = nif.blocks.get_mut(shader_id) else {
            continue;
        };
        if !matches!(
            shader.type_name.as_str(),
            "BSLightingShaderProperty" | "BSEffectShaderProperty"
        ) {
            continue;
        }
        let flags = value_u64(shader.get_field("Shader Flags 1")).unwrap_or_default();
        if flags & SLSF1_SKINNED == 0 {
            continue;
        }
        let updated = flags & !SLSF1_SKINNED;
        shader.set_field("Shader Flags 1", NifValue::UInt(updated));
        if shader.fields.contains_key("Shader Flags 1:FO4") {
            shader
                .fields
                .insert("Shader Flags 1:FO4".to_string(), NifValue::UInt(updated));
        }
        cleared += 1;
    }

    if cleared > 0 {
        report.changes.push(format!(
            "Shader skin flags: cleared Skinned from {cleared} shader(s) used only by static shapes"
        ));
    }
}

fn shape_has_skin(block: &NifBlock) -> bool {
    if field_ref(block, "Skin").is_some_and(|id| id >= 0)
        || field_ref(block, "Skin Instance").is_some_and(|id| id >= 0)
    {
        return true;
    }
    if field_ref(block, "Skin").is_some_and(|id| id < 0)
        || field_ref(block, "Skin Instance").is_some_and(|id| id < 0)
    {
        return false;
    }
    block
        .get_field("Vertex Desc")
        .is_some_and(|value| ((value.as_i64() >> 44) & VF_SKINNED) != 0)
}

fn convert_tall_grass(nif: &mut NifFile, block: &NifBlock) -> usize {
    let texset_id =
        build_fo4_texture_set(nif, string_field(block, "File Name").unwrap_or_default());
    let mut fields = IndexMap::new();
    fields.insert(
        "Name".to_string(),
        block
            .get_field("Name")
            .cloned()
            .unwrap_or(NifValue::String(String::new())),
    );
    fields.insert("Shader Type".to_string(), NifValue::UInt(0));
    fields.insert("Texture Set".to_string(), NifValue::Ref(texset_id as i32));
    fields.insert(
        "Shader Flags 1".to_string(),
        NifValue::UInt(FO4_TALL_GRASS_SHADER_FLAGS_1),
    );
    fields.insert(
        "Shader Flags 1:FO4".to_string(),
        NifValue::UInt(FO4_TALL_GRASS_SHADER_FLAGS_1),
    );
    fields.insert(
        "Shader Flags 2".to_string(),
        NifValue::UInt(FO4_TALL_GRASS_SHADER_FLAGS_2),
    );
    fields.insert(
        "Shader Flags 2:FO4".to_string(),
        NifValue::UInt(FO4_TALL_GRASS_SHADER_FLAGS_2),
    );
    fields.insert("UV Offset".to_string(), tex_coord([0.0, 0.0]));
    fields.insert("UV Scale".to_string(), tex_coord([1.0, 1.0]));
    fields.insert("Emissive Color".to_string(), NifValue::Color3([0.0; 3]));
    fields.insert("Emissive Multiple".to_string(), NifValue::Float(1.0));
    fields.insert("Root Material".to_string(), NifValue::String(String::new()));
    // Grass UVs overhang their atlas cell; wrapping samples the opposite atlas edge.
    fields.insert("Texture Clamp Mode".to_string(), NifValue::UInt(0));
    fields.insert("Alpha".to_string(), NifValue::Float(1.0));
    fields.insert("Refraction Strength".to_string(), NifValue::Float(0.0));
    fields.insert("Smoothness".to_string(), NifValue::Float(0.282));
    fields.insert("Specular Color".to_string(), NifValue::Color3([1.0; 3]));
    fields.insert("Specular Strength".to_string(), NifValue::Float(1.0));
    fields.insert("Subsurface Rolloff".to_string(), NifValue::Float(10.0));
    fields.insert(
        "Rimlight Power".to_string(),
        NifValue::Float(f32::MAX as f64),
    );
    fields.insert("Backlight Power".to_string(), NifValue::Float(0.0));
    fields.insert(
        "Grayscale to Palette Scale".to_string(),
        NifValue::Float(1.0),
    );
    fields.insert("Fresnel Power".to_string(), NifValue::Float(5.0));
    fields.insert("Wetness".to_string(), default_fo4_wetness());
    nif.add_block("BSLightingShaderProperty", Some(fields))
}

fn convert_pp_lighting(nif: &mut NifFile, block: &NifBlock) -> usize {
    let texset_ref = resolve_texset(nif, block);
    let glow = string_field(block, "Shader Type").is_some_and(|name| name == "Glow Shader");
    let mut flags_1 = flag_names_to_bits(block.get_field("Shader Flags"), true)
        & FO4_LEGACY_PP_SHADER_FLAGS_1_MASK;
    let mut flags_2 = flag_names_to_bits(block.get_field("Shader Flags 2"), false)
        & FO4_LEGACY_PP_SHADER_FLAGS_2_MASK;
    if glow {
        flags_1 |= SLSF1_OWN_EMIT;
        flags_2 |= SLSF2_GLOW_MAP;
    }
    let mut fields = IndexMap::new();
    fields.insert(
        "Name".to_string(),
        block
            .get_field("Name")
            .cloned()
            .unwrap_or(NifValue::String(String::new())),
    );
    fields.insert("Shader Type".to_string(), NifValue::UInt(if glow { BSLSP_SHADER_TYPE_GLOW } else { 0 }));
    fields.insert("Texture Set".to_string(), NifValue::Ref(texset_ref));
    fields.insert("Shader Flags 1".to_string(), NifValue::UInt(flags_1));
    fields.insert("Shader Flags 1:FO4".to_string(), NifValue::UInt(flags_1));
    fields.insert("Shader Flags 2".to_string(), NifValue::UInt(flags_2));
    fields.insert("Shader Flags 2:FO4".to_string(), NifValue::UInt(flags_2));
    fields.insert("UV Offset".to_string(), legacy_uv(block, "UV Offset", [0.0, 0.0]));
    fields.insert("UV Scale".to_string(), legacy_uv(block, "UV Scale", [1.0, 1.0]));
    fields.insert("Emissive Color".to_string(), NifValue::Color3([0.0; 3]));
    fields.insert("Emissive Multiple".to_string(), NifValue::Float(1.0));
    fields.insert("Root Material".to_string(), NifValue::String(String::new()));
    fields.insert(
        "Texture Clamp Mode".to_string(),
        block
            .get_field("Texture Clamp Mode")
            .cloned()
            .unwrap_or(NifValue::UInt(0)),
    );
    fields.insert("Alpha".to_string(), NifValue::Float(1.0));
    fields.insert(
        "Refraction Strength".to_string(),
        NifValue::Float(value_f64(block.get_field("Refraction Strength")).unwrap_or(0.0)),
    );
    // A material-less shape keeps Gamebryo's default NiMaterialProperty glossiness (10).
    fields.insert(
        "Smoothness".to_string(),
        NifValue::Float(f64::from(
            materials_native::texture_convert::legacy_specular_exponent_to_fo4_material_smoothness(
                LEGACY_DEFAULT_GLOSSINESS,
            ),
        )),
    );
    fields.insert("Specular Color".to_string(), NifValue::Color3([1.0; 3]));
    fields.insert("Specular Strength".to_string(), NifValue::Float(1.0));
    fields.insert("Subsurface Rolloff".to_string(), NifValue::Float(0.0));
    fields.insert(
        "Rimlight Power".to_string(),
        NifValue::Float(f32::MAX as f64),
    );
    fields.insert("Backlight Power".to_string(), NifValue::Float(0.0));
    fields.insert(
        "Grayscale to Palette Scale".to_string(),
        NifValue::Float(1.0),
    );
    fields.insert("Fresnel Power".to_string(), NifValue::Float(5.0));
    fields.insert("Wetness".to_string(), default_fo4_wetness());
    if legacy_pp_is_skin(block) {
        apply_fo4_skin_tint(&mut fields, flags_1);
    }
    nif.add_block("BSLightingShaderProperty", Some(fields))
}

/// FO3/FNV exposed skin (bare arms, hands, legs inside an outfit) is `SHADER_SKIN` (14; the FO4 enum
/// names that value "Sparkle Snow") and takes the actor's FaceGen tint there.
fn legacy_pp_is_skin(block: &NifBlock) -> bool {
    match block.get_field("Shader Type") {
        Some(NifValue::String(name)) => matches!(name.as_str(), "Sparkle Snow" | "SHADER_SKIN" | "Skin"),
        value => value_u64(value) == Some(14),
    }
}

const SLSF1_FACE: u64 = 1 << 10;
const SLSF1_SKIN_TINT: u64 = 1 << 21;

/// FO4's skin-tint path, as the vanilla body sets it up: shader type Skin Tint with `Skin_Tint` (the legacy FaceGen bit
/// lands on FO4's head-only `Face`), subsurface rolloff 0.5 and backlight 0.05. The BGSM carries the matching `SkinTint`.
pub(crate) fn apply_fo4_skin_tint(fields: &mut IndexMap<String, NifValue>, flags_1: u64) {
    let flags_1 = (flags_1 & !SLSF1_FACE) | SLSF1_SKIN_TINT | SLSF1_CAST_SHADOWS;
    fields.insert("Shader Type".to_string(), NifValue::UInt(BSLSP_SHADER_TYPE_SKIN_TINT));
    fields.insert("Shader Flags 1".to_string(), NifValue::UInt(flags_1));
    fields.insert("Shader Flags 1:FO4".to_string(), NifValue::UInt(flags_1));
    fields.insert("Subsurface Rolloff".to_string(), NifValue::Float(0.5));
    fields.insert("Backlight Power".to_string(), NifValue::Float(0.05));
    fields.insert("Root Material".to_string(), NifValue::String("template/SkinTemplate_Wet.bgsm".to_string()));
    fields.insert("Skin Tint Color".to_string(), NifValue::Color3([0.0; 3]));
    fields.insert("Skin Tint Alpha".to_string(), NifValue::Float(0.0));
}

fn build_fo4_texture_set(nif: &mut NifFile, slot_zero_path: String) -> usize {
    let mut textures = vec![NifValue::String(String::new()); FO4_TEXTURE_SLOT_COUNT];
    if !slot_zero_path.is_empty() {
        textures[0] = NifValue::String(slot_zero_path);
    }
    let mut fields = IndexMap::new();
    fields.insert(
        "Num Textures".to_string(),
        NifValue::UInt(FO4_TEXTURE_SLOT_COUNT as u64),
    );
    fields.insert("Textures".to_string(), NifValue::Array(textures));
    nif.add_block("BSShaderTextureSet", Some(fields))
}

fn resolve_texset(nif: &mut NifFile, block: &NifBlock) -> i32 {
    let Some(texset_ref) = field_ref(block, "Texture Set").filter(|id| *id >= 0) else {
        return -1;
    };
    let Some(texset) = nif.blocks.get_mut(texset_ref as usize) else {
        return -1;
    };
    if texset.type_name != "BSShaderTextureSet" {
        return -1;
    }
    resize_texture_set(texset);
    texset.block_id as i32
}

fn resize_texture_set(texset: &mut NifBlock) {
    let mut textures = value_array(texset.get_field("Textures"));
    textures.resize(FO4_TEXTURE_SLOT_COUNT, NifValue::String(String::new()));
    textures.truncate(FO4_TEXTURE_SLOT_COUNT);
    texset.set_field(
        "Num Textures",
        NifValue::UInt(FO4_TEXTURE_SLOT_COUNT as u64),
    );
    texset.set_field("Textures", NifValue::Array(textures));
}

const LEGACY_DEFAULT_GLOSSINESS: f32 = 10.0;
const STASHED_LEGACY_MATERIAL: &str = "B21 Legacy Material";
/// Set on a legacy shader whose shape's NiStencilProperty draws both faces: FO3/FNV say double-sided there,
/// FO4 in the shader's Double_Sided flag.
const STASHED_LEGACY_DOUBLE_SIDED: &str = "B21 Legacy Double Sided";
/// The shape whose material a legacy material controller animated. A name, not a ref: block removal
/// only remaps schema fields, and shape names survive the conversion.
const LEGACY_MATERIAL_CONTROLLER_SHAPE: &str = "B21 Legacy Material Shape";

/// Copies each geometry's NiMaterialProperty onto the legacy shader in the same property list, before the shape
/// conversions drop those lists. Block order can't pair them: FNV/FO3 meshes often write one shared material ahead of
/// every shader. The stash is not a schema field, so it is never written.
fn stash_legacy_shader_materials(nif: &mut NifFile) {
    let mut stashes = Vec::new();
    let mut controller_shapes = Vec::new();
    let mut texture_transforms = Vec::new();
    let mut uv_stashes = Vec::new();
    let mut double_sided = Vec::new();
    for block in &nif.blocks {
        let properties = ref_array(block.get_field("Properties"));
        if let Some(name) = string_field(block, "Name")
            && let Some(texturing) = properties.iter().find_map(|id| {
                nif.get_block(*id as usize).filter(|property| property.type_name == "NiTexturingProperty")
            })
            && let Some(NifValue::Struct(base)) = texturing.get_field("Base Texture")
            && let Ok((uv_offset, uv_scale)) = crate::tes_shield::uv_transform(base)
        {
            texture_transforms.push((texturing.block_id, name, base.clone()));
            for id in &properties {
                if nif.get_block(*id as usize).is_some_and(|property| {
                    matches!(property.type_name.as_str(), "BSShaderPPLightingProperty" | "BSShaderNoLightingProperty")
                }) {
                    uv_stashes.push((*id as usize, uv_offset.clone(), uv_scale.clone()));
                }
            }
        }
        if properties.iter().any(|id| nif.get_block(*id as usize).is_some_and(stencil_draws_both_faces)) {
            double_sided.extend(properties.iter().map(|id| *id as usize));
        }
        let Some(material) = properties.iter().find_map(|id| {
            nif.get_block(*id as usize)
                .filter(|property| property.type_name == "NiMaterialProperty")
        }) else {
            continue;
        };
        if let Some(name) = string_field(block, "Name") {
            let mut next = field_ref(material, "Controller");
            while let Some(controller) = next.filter(|id| *id >= 0).and_then(|id| nif.get_block(id as usize)) {
                controller_shapes.push((controller.block_id, name.clone()));
                next = field_ref(controller, "Next Controller");
                if controller_shapes.len() > nif.blocks.len() {
                    break; // a cyclic chain
                }
            }
        }
        for id in &properties {
            if nif.get_block(*id as usize).is_some_and(|property| {
                matches!(
                    property.type_name.as_str(),
                    "BSShaderPPLightingProperty" | "BSShaderNoLightingProperty"
                )
            }) {
                stashes.push((*id as usize, material.fields.clone()));
            }
        }
    }
    for (shader_id, fields) in stashes {
        if let Some(shader) = nif.blocks.get_mut(shader_id)
            && shader.get_field(STASHED_LEGACY_MATERIAL).is_none()
        {
            shader.set_field(STASHED_LEGACY_MATERIAL, NifValue::Struct(fields));
        }
    }
    for shader_id in double_sided {
        if let Some(shader) = nif.blocks.get_mut(shader_id).filter(|block| {
            matches!(block.type_name.as_str(), "TallGrassShaderProperty" | "BSShaderPPLightingProperty" | "BSShaderNoLightingProperty")
        }) {
            shader.set_field(STASHED_LEGACY_DOUBLE_SIDED, NifValue::Bool(true));
        }
    }
    for (controller_id, name) in controller_shapes {
        tag_legacy_controller_shape(&mut nif.blocks[controller_id], &name);
    }
    // The legacy shaders read these back as their UV transform (`legacy_uv`), as Oblivion's prepared ones do.
    for (shader_id, uv_offset, uv_scale) in uv_stashes {
        let shader = &mut nif.blocks[shader_id];
        if shader.get_field("UV Offset").is_none() {
            shader.set_field("UV Offset", uv_offset);
            shader.set_field("UV Scale", uv_scale);
        }
    }
    for (texturing_id, name, base) in texture_transforms {
        adopt_texture_transform_controllers(nif, texturing_id, &name, &base);
    }
}

/// FNV/FO3/Oblivion scroll and stretch a base map with NiTextureTransformControllers; FO4 animates the shader's UV
/// Offset/Scale. Tags the base-map controllers with the shape for `convert_legacy_material_controllers` and re-expresses
/// translation keys against `uv_transform`'s folded offset.
/// shortcut: scale keys stay raw, so a scale animation pivots on UV 0 rather than the transform centre; fold them against
/// the centre too if a stretching effect visibly drifts.
pub(crate) fn adopt_texture_transform_controllers(
    nif: &mut NifFile,
    texturing_id: usize,
    shape_name: &str,
    base: &IndexMap<String, NifValue>,
) {
    let Ok((NifValue::Struct(offset), NifValue::Struct(scale))) = crate::tes_shield::uv_transform(base) else {
        return;
    };
    let translation = match base.get("Translation") {
        Some(NifValue::Struct(fields)) => fields.clone(),
        _ => IndexMap::new(),
    };
    let axis = |fields: &IndexMap<String, NifValue>, key: &str, default: f64| {
        value_f64(fields.get(key)).unwrap_or(default)
    };
    let mut next = field_ref(&nif.blocks[texturing_id], "Controller");
    let mut seen = HashSet::new();
    let mut folded_data = HashSet::new();
    while let Some(controller_id) = next.filter(|id| *id >= 0).map(|id| id as usize) {
        if !seen.insert(controller_id) || controller_id >= nif.blocks.len() {
            break; // a cyclic chain
        }
        next = field_ref(&nif.blocks[controller_id], "Next Controller");
        let controller = &mut nif.blocks[controller_id];
        if controller.type_name != "NiTextureTransformController" || !transforms_base_map(controller) {
            continue;
        }
        let folded_for_another_shape = !legacy_controller_shapes(controller).is_empty();
        tag_legacy_controller_shape(controller, shape_name);
        if folded_for_another_shape {
            continue;
        }
        let key = match texture_transform_member(controller) {
            Some(0) => "u",
            Some(1) => "v",
            _ => continue,
        };
        let (offset, scale, start) = (axis(&offset, key, 0.0), axis(&scale, key, 1.0), axis(&translation, key, 0.0));
        let Some(data_id) = field_ref(controller, "Interpolator")
            .filter(|id| *id >= 0)
            .and_then(|id| nif.get_block(id as usize))
            .and_then(|interpolator| field_ref(interpolator, "Data"))
            .filter(|id| *id >= 0 && folded_data.insert(*id))
        else {
            continue;
        };
        let Some(NifValue::Struct(data)) = nif.blocks.get_mut(data_id as usize).and_then(|block| block.fields.get_mut("Data"))
        else {
            continue;
        };
        let Some(NifValue::Array(keys)) = data.get_mut("Keys") else {
            continue;
        };
        for key in keys {
            let NifValue::Struct(key) = key else { continue };
            if let Some(value) = value_f64(key.get("Value")) {
                key.insert("Value".to_string(), NifValue::Float(offset + scale * (value - start)));
            }
            for tangent in ["Forward", "Backward"] {
                if let Some(value) = value_f64(key.get(tangent)) {
                    key.insert(tangent.to_string(), NifValue::Float(scale * value));
                }
            }
        }
    }
}

fn tag_legacy_controller_shape(controller: &mut NifBlock, shape: &str) {
    let mut shapes = value_array(controller.get_field(LEGACY_MATERIAL_CONTROLLER_SHAPE));
    if !shapes.iter().any(|known| nif_value_string(known) == Some(shape)) {
        shapes.push(NifValue::String(shape.to_string()));
        controller.set_field(LEGACY_MATERIAL_CONTROLLER_SHAPE, NifValue::Array(shapes));
    }
}

fn legacy_controller_shapes(controller: &NifBlock) -> Vec<String> {
    value_array(controller.get_field(LEGACY_MATERIAL_CONTROLLER_SHAPE))
        .iter()
        .filter_map(nif_value_string)
        .map(str::to_owned)
        .collect()
}

fn clone_nif_block(nif: &mut NifFile, block_id: usize) -> usize {
    let block = &nif.blocks[block_id];
    let (type_name, fields) = (block.type_name.clone(), block.fields.clone());
    nif.add_block(type_name, Some(fields))
}

fn transforms_base_map(controller: &NifBlock) -> bool {
    match controller.get_field("Texture Slot") {
        Some(NifValue::String(slot)) => slot == "BASE_MAP",
        Some(slot) => slot.as_i64() == 0,
        None => true,
    }
}

/// `TransformMember`: 0/1 translate U/V, 2 rotate, 3/4 scale U/V.
fn texture_transform_member(controller: &NifBlock) -> Option<i64> {
    match controller.get_field("Operation")? {
        NifValue::String(operation) => {
            ["TT_TRANSLATE_U", "TT_TRANSLATE_V", "TT_ROTATE", "TT_SCALE_U", "TT_SCALE_V"]
                .iter()
                .position(|name| name == operation)
                .map(|index| index as i64)
        }
        operation => Some(operation.as_i64()),
    }
}

/// Gamebryo's DRAW_BOTH (3): Oblivion's own `Draw Mode` field, FO3/FNV's bits 10-11 of `Flags`.
fn stencil_draws_both_faces(property: &NifBlock) -> bool {
    property.type_name == "NiStencilProperty"
        && (value_u64(property.get_field("Draw Mode")) == Some(3)
            || value_u64(property.get_field("Flags")).is_some_and(|flags| flags >> 10 & 3 == 3))
}

fn stashed_legacy_material(shader: &NifBlock) -> Option<NifBlock> {
    let Some(NifValue::Struct(fields)) = shader.get_field(STASHED_LEGACY_MATERIAL) else {
        return None;
    };
    let mut material = NifBlock::new(shader.block_id, "NiMaterialProperty");
    material.fields = fields.clone();
    Some(material)
}

fn pair_direct_materials(nif: &NifFile) -> HashMap<usize, usize> {
    let mut pairs = HashMap::new();
    let mut last_shader_id = None;
    let mut blocks: Vec<&NifBlock> = nif.blocks.iter().collect();
    blocks.sort_by_key(|block| block.block_id);
    for block in blocks {
        if matches!(
            block.type_name.as_str(),
            "BSShaderPPLightingProperty" | "BSShaderNoLightingProperty"
        ) {
            last_shader_id = Some(block.block_id);
            continue;
        }
        if block.type_name == "NiMaterialProperty" {
            if let Some(shader_id) = last_shader_id.take() {
                pairs.insert(shader_id, block.block_id);
            }
        }
    }
    pairs
}

fn apply_material(shader: &mut NifBlock, material: &NifBlock) {
    // NiMaterialProperty Specular Color is not read by the FO3/FNV lighting shaders (vanilla shiny meshes ship it black), so
    // the FO4 specular colour stays white.
    if let Some(value) = material.get_field("Emissive Color").cloned() {
        shader.set_field("Emissive Color", value);
    }
    if let Some(alpha) = value_f64(material.get_field("Alpha")) {
        shader.set_field("Alpha", NifValue::Float(alpha));
    }
    if let Some(glossiness) = value_f64(material.get_field("Glossiness")) {
        shader.set_field(
            "Smoothness",
            NifValue::Float(f64::from(
                materials_native::texture_convert::legacy_specular_exponent_to_fo4_material_smoothness(
                    glossiness as f32,
                ),
            )),
        );
    }
    if let Some(emissive_mult) = value_f64(material.get_field("Emissive Mult")) {
        shader.set_field("Emissive Multiple", NifValue::Float(emissive_mult));
    }
}

fn prepare_fo76_nuke_sequences(nif: &mut NifFile, src: &Path, report: &mut ConvertFileReport) {
    let filename = src
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    if !matches!(filename.as_str(), "nuke76down.nif" | "nuke76explosion.nif")
        || !nif.blocks.iter().any(|block| {
            block.type_name == "NiControllerSequence"
                && string_field(block, "Name").as_deref() == Some("PlayAnim01")
        })
    {
        return;
    }
    let graphs = nif
        .blocks
        .iter()
        .filter(|block| {
            block.type_name == "BSBehaviorGraphExtraData"
                && string_field(block, "Behaviour Graph File").is_some_and(|path| {
                    path.replace('\\', "/")
                        .eq_ignore_ascii_case("UniqueBehaviors/Nuke76Synced/Nuke76Synced.hkx")
                })
        })
        .map(|block| block.block_id)
        .collect::<HashSet<_>>();
    if graphs.is_empty() {
        return;
    }
    // FO76's graph scrubs sequence time; the EN07 patch plays PlayAnim01 directly.
    // Unlink before removal: FO4's extra-data clone dereferences every array entry.
    for block in &mut nif.blocks {
        let Some(NifValue::Array(refs)) = block.get_field("Extra Data List") else {
            continue;
        };
        let kept = refs
            .iter()
            .filter(|value| !graphs.contains(&(value.as_i64() as usize)))
            .cloned()
            .collect::<Vec<_>>();
        if kept.len() != refs.len() {
            block.set_field("Num Extra Data List", NifValue::UInt(kept.len() as u64));
            block.set_field("Extra Data List", NifValue::Array(kept));
        }
    }
    remove_blocks(nif, graphs);
    report.changes.push(format!(
        "Prepared FO76 nuke effect for local sequence playback: {filename}"
    ));
}

fn normalize_fo76_nuke_visuals(nif: &mut NifFile, src: &Path, report: &mut ConvertFileReport) {
    let filename = src
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let mut markers = 0;
    let mut smoke_layers = 0;
    if filename == "nuke76down.nif" {
        for block in &mut nif.blocks {
            if block.type_name != "BSTriShape"
                || !string_field(block, "Name").is_some_and(|name| {
                    name.eq_ignore_ascii_case("EditorMarker")
                        || name.to_ascii_lowercase().starts_with("editormarker:")
                })
            {
                continue;
            }
            let flags = value_u64(block.get_field("Flags")).unwrap_or(0);
            if flags & 1 == 0 {
                block.set_field("Flags", NifValue::UInt(flags | 1));
                markers += 1;
            }
        }
    } else if filename == "nuke76explosion.nif" {
        let smoke_shaders = nif.blocks.iter().filter(|block| {
            block.type_name == "BSLightingShaderProperty"
                && string_field(block, "Name").unwrap_or_default().is_empty()
                && field_ref(block, "Texture Set")
                    .and_then(|id| usize::try_from(id).ok())
                    .and_then(|id| nif.get_block(id))
                    .and_then(|set| match set.get_field("Textures") {
                        Some(NifValue::Array(slots)) => slots.get(3),
                        _ => None,
                    })
                    .is_some_and(|value| matches!(value, NifValue::String(path)
                        if path.replace('\\', "/").eq_ignore_ascii_case("textures/effects/gradients/nuke76smokegrad.dds")))
        }).map(|block| block.block_id).collect::<Vec<_>>();
        for id in smoke_shaders {
            let shader = &mut nif.blocks[id];
            if value_f64(shader.get_field("Emissive Multiple")).is_some_and(|gain| gain > 1.0) {
                // FO4 applies this inline gain without FO76's luminance/exposure controls, so match the gain ceiling used
                // when downgrading external effect BGSMs.
                shader.set_field("Emissive Multiple", NifValue::Float(1.0));
                smoke_layers += 1;
            }
        }
    }
    if markers + smoke_layers > 0 {
        report.changes.push(format!(
            "FO76 nuke visuals: hid {markers} editor marker(s), normalized emission on {smoke_layers} smoke layer(s)"
        ));
    }
}

fn repair_fo76_held_prop_transform(nif: &mut NifFile, src: &Path, report: &mut ConvertFileReport) {
    let filename = src
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let (attachment, replace_motion) = match filename.as_str() {
        "animobjectacousticguitar.nif" => ("AnimObjectL1", false),
        "animobject_atx_alienwhackamole_mallet.nif" => ("AnimObjectR1", true),
        _ => return,
    };
    let Some(root) = nif.get_block(0) else { return };
    if !ref_array(root.get_field("Extra Data List"))
        .iter()
        .any(|id| {
            usize::try_from(*id)
                .ok()
                .and_then(|id| nif.get_block(id))
                .is_some_and(|block| {
                    block.type_name == "NiStringExtraData"
                        && string_field(block, "Name")
                            .is_some_and(|name| name.eq_ignore_ascii_case("Prn"))
                        && string_field(block, "String Data").as_deref() == Some(attachment)
                })
        })
    {
        return;
    }
    let Some(controller_id) = field_ref(root, "Controller").filter(|id| *id >= 0) else {
        return;
    };
    let Some(controller) = nif.get_block(controller_id as usize) else {
        return;
    };
    if controller.type_name != "NiTransformController" || field_ref(controller, "Target") != Some(0)
    {
        return;
    }
    let Some(interpolator_id) = field_ref(controller, "Interpolator").filter(|id| *id >= 0) else {
        return;
    };
    let Some(interpolator) = nif.get_block(interpolator_id as usize) else {
        return;
    };
    if interpolator.type_name != "NiTransformInterpolator"
        || (!replace_motion && field_ref(interpolator, "Data") != Some(-1))
    {
        return;
    }
    let Some(NifValue::Struct(mut transform)) = interpolator.get_field("Transform").cloned() else {
        return;
    };
    // The actor's attachment bone already supplies placement; these exports add a stale offset on top.
    transform.insert("Translation".into(), NifValue::Vec3([0.0; 3]));
    if replace_motion {
        transform.insert(
            "Rotation".into(),
            NifValue::Quaternion([1.0, 0.0, 0.0, 0.0]),
        );
        transform.insert("Scale".into(), NifValue::Float(1.0));
    }
    let transform = NifValue::Struct(transform);
    if interpolator.get_field("Transform") == Some(&transform)
        && field_ref(interpolator, "Data") == Some(-1)
    {
        return;
    }
    let reachable_before = reachable_block_ids_excluding(nif, &HashSet::new());
    nif.blocks[interpolator_id as usize].set_field("Transform", transform);
    if replace_motion {
        nif.blocks[interpolator_id as usize].set_field("Data", NifValue::Ref(-1));
        let reachable_after = reachable_block_ids_excluding(nif, &HashSet::new());
        let orphaned = reachable_before
            .difference(&reachable_after)
            .copied()
            .collect::<Vec<_>>();
        nif.remove_blocks(&orphaned);
    }
    report.changes.push(format!(
        "Pinned FO76 held-prop root transform to {attachment}: {filename}"
    ));
}

fn fix_fo76_float_controllers(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut dropped_ids = HashSet::new();
    let mut effect_remapped = 0usize;
    let mut lighting_remapped = 0usize;

    for block in nif.blocks.iter_mut() {
        match block.type_name.as_str() {
            "BSEffectShaderPropertyFloatController" => {
                let Some(value) = value_u64(block.get_field("Controlled Variable")) else {
                    continue;
                };
                let Some(mapped) = (match value {
                    11 => Some(6),
                    12 => Some(7),
                    13 => Some(8),
                    14 => Some(9),
                    _ => None,
                }) else {
                    continue;
                };
                block.set_field("Controlled Variable", NifValue::UInt(mapped));
                effect_remapped += 1;
            }
            "BSLightingShaderPropertyFloatController" => {
                let Some(value) = value_u64(block.get_field("Controlled Variable")) else {
                    continue;
                };
                if value == 3 {
                    block.set_field("Controlled Variable", NifValue::UInt(11));
                    lighting_remapped += 1;
                } else if matches!(value, 4 | 13 | 14) {
                    dropped_ids.insert(block.block_id);
                }
            }
            _ => {}
        }
    }

    let rewired = remove_controllers_from_chains(nif, &dropped_ids);

    if effect_remapped > 0 || lighting_remapped > 0 || !dropped_ids.is_empty() {
        report.changes.push(format!(
            "Float controllers: remapped {effect_remapped} effect + {lighting_remapped} lighting; removed {} orphan lighting controller(s) with unmapped FO76 Controlled Variable (rewired {rewired} chain link(s))",
            dropped_ids.len()
        ));
    }
}

/// FO76 keys an "off" emissive colour below zero and shows it as black. FO4 turns a negative channel into NaN (`pow` of a
/// negative), so the lamp's colour reads `0,NaN,NaN`.
fn clamp_fo76_negative_emissive_keys(nif: &mut NifFile, report: &mut ConvertFileReport) {
    const LSCC_EMISSIVE_COLOR: u64 = 1;
    let emissive_controllers: HashSet<i32> = nif
        .blocks
        .iter()
        .filter(|block| {
            block.type_name == "BSLightingShaderPropertyColorController"
                && value_u64(block.get_field("Controlled Color")) == Some(LSCC_EMISSIVE_COLOR)
        })
        .map(|block| block.block_id as i32)
        .collect();
    if emissive_controllers.is_empty() {
        return;
    }
    let mut interpolators: Vec<i32> = nif
        .blocks
        .iter()
        .filter(|block| emissive_controllers.contains(&(block.block_id as i32)))
        .filter_map(|block| field_ref(block, "Interpolator"))
        .collect();
    for sequence in nif.blocks.iter().filter(|block| block.type_name == "NiControllerSequence") {
        for entry in value_array(sequence.get_field("Controlled Blocks")) {
            let NifValue::Struct(fields) = entry else {
                continue;
            };
            if value_ref(fields.get("Controller")).is_some_and(|id| emissive_controllers.contains(&id)) {
                interpolators.extend(value_ref(fields.get("Interpolator")));
            }
        }
    }
    let data_ids: HashSet<usize> = interpolators
        .into_iter()
        .filter(|id| *id >= 0)
        .filter_map(|id| nif.get_block(id as usize))
        .filter(|block| block.type_name == "NiPoint3Interpolator")
        .filter_map(|block| field_ref(block, "Data"))
        .filter(|id| *id >= 0)
        .map(|id| id as usize)
        .collect();
    let mut clamped = 0usize;
    for data_id in data_ids {
        let Some(NifValue::Struct(data)) = nif.blocks.get_mut(data_id).and_then(|block| block.fields.get_mut("Data"))
        else {
            continue;
        };
        let Some(NifValue::Array(keys)) = data.get_mut("Keys") else {
            continue;
        };
        for key in keys {
            let NifValue::Struct(key) = key else { continue };
            let Some(NifValue::Struct(value)) = key.get_mut("Value") else { continue };
            let mut negative = false;
            for channel in value.values_mut() {
                if let NifValue::Float(channel) = channel
                    && *channel < 0.0
                {
                    *channel = 0.0;
                    negative = true;
                }
            }
            clamped += usize::from(negative);
        }
    }
    if clamped > 0 {
        report.changes.push(format!(
            "BSLightingShaderPropertyColorController: clamped {clamped} negative FO76 emissive colour key(s) to black"
        ));
    }
}

/// Splices `dropped_ids` out of every controller chain, then removes them with whatever only they kept reachable
/// (interpolators, key data). Returns the number of rewired chain links.
fn remove_controllers_from_chains(nif: &mut NifFile, dropped_ids: &HashSet<usize>) -> usize {
    if dropped_ids.is_empty() {
        return 0;
    }
    let mut rewired = 0usize;
    let reachable_before = reachable_block_ids_excluding(nif, &HashSet::new());
    let next_by_id: HashMap<usize, i32> = nif
        .blocks
        .iter()
        .filter(|block| dropped_ids.contains(&block.block_id))
        .map(|block| {
            (
                block.block_id,
                field_ref(block, "Next Controller").unwrap_or(-1),
            )
        })
        .collect();
    for block in nif.blocks.iter_mut() {
        for field_name in ["Controller", "Next Controller"] {
            let Some(cur) = field_ref(block, field_name) else {
                continue;
            };
            if cur < 0 || !dropped_ids.contains(&(cur as usize)) {
                continue;
            }
            let new_ref = next_alive_controller(cur, dropped_ids, &next_by_id);
            if new_ref != cur {
                block.set_field(field_name, NifValue::Ref(new_ref));
                rewired += 1;
            }
        }
    }
    let reachable_after = reachable_block_ids_excluding(nif, dropped_ids);
    let mut newly_unreachable = reachable_before
        .difference(&reachable_after)
        .copied()
        .collect::<HashSet<_>>();
    newly_unreachable.extend(dropped_ids.iter().copied());
    remove_blocks(nif, newly_unreachable);
    rewired
}

/// FO4's NiPSysRotationModifier has no dampening term (the FO76-only fields are dropped on write), so the FO76 controller
/// that animates it has nothing to drive and its RTTI name would fail the whole FO4 file load.
fn strip_fo76_rot_dampening_controllers(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let dropped_ids: HashSet<usize> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "NiPSysRotDampeningCtlr")
        .map(|block| block.block_id)
        .collect();
    if dropped_ids.is_empty() {
        return;
    }

    let mut unlinked = 0usize;
    for sequence in nif.blocks.iter_mut() {
        if sequence.type_name != "NiControllerSequence" {
            continue;
        }
        let Some(NifValue::Array(entries)) = sequence.get_field("Controlled Blocks").cloned()
        else {
            continue;
        };
        let before = entries.len();
        let retained: Vec<NifValue> = entries
            .into_iter()
            .filter(|entry| {
                let NifValue::Struct(fields) = entry else {
                    return true;
                };
                !value_ref(fields.get("Controller"))
                    .is_some_and(|id| id >= 0 && dropped_ids.contains(&(id as usize)))
            })
            .collect();
        if retained.len() == before {
            continue;
        }
        unlinked += before - retained.len();
        sequence.set_field(
            "Num Controlled Blocks",
            NifValue::UInt(retained.len() as u64),
        );
        sequence.set_field("Controlled Blocks", NifValue::Array(retained));
    }

    let rewired = remove_controllers_from_chains(nif, &dropped_ids);
    report.changes.push(format!(
        "Removed {} FO76 NiPSysRotDampeningCtlr block(s) (rewired {rewired} chain link(s), dropped {unlinked} sequence link(s))",
        dropped_ids.len()
    ));
}

fn reachable_block_ids_excluding(nif: &NifFile, excluded: &HashSet<usize>) -> HashSet<usize> {
    let mut reachable = HashSet::new();
    let mut pending = nif
        .header
        .footer_roots
        .iter()
        .copied()
        .filter(|root| *root >= 0)
        .map(|root| root as usize)
        .filter(|root| !excluded.contains(root))
        .collect::<Vec<_>>();
    while let Some(block_id) = pending.pop() {
        if block_id >= nif.blocks.len()
            || excluded.contains(&block_id)
            || !reachable.insert(block_id)
        {
            continue;
        }
        pending.extend(
            conversion_block_refs(&nif.blocks[block_id])
                .into_iter()
                .filter(|reference| *reference >= 0)
                .map(|reference| reference as usize)
                .filter(|reference| !excluded.contains(reference)),
        );
    }
    reachable
}

fn conversion_block_refs(block: &NifBlock) -> Vec<i32> {
    let mut refs = block.get_refs(&crate::schema::SCHEMA);
    if block.type_name == "BSProceduralLightningController" {
        refs.extend(
            (1..=9)
                .filter_map(|index| field_ref(block, &format!("Interpolator {index}")))
                .filter(|reference| *reference >= 0),
        );
    }
    refs
}

fn next_alive_controller(
    mut reference: i32,
    dropped_ids: &HashSet<usize>,
    next_by_id: &HashMap<usize, i32>,
) -> i32 {
    let mut seen = HashSet::new();
    while reference >= 0
        && dropped_ids.contains(&(reference as usize))
        && seen.insert(reference as usize)
    {
        reference = *next_by_id.get(&(reference as usize)).unwrap_or(&-1);
    }
    reference
}

/// F4FS reads an inline effect shader's exposure inputs (FO76's luminance block, which the 130
/// layout cannot hold) from this NiStringExtraData: "offset min max".
const F4FS_EFFECT_EXPOSURE_EXTRA_DATA: &str = "F4FS_EffectExposure";
/// The same for an inline lighting shader: "lum offset min max" (F4FS Materials/LightingExposure.h).
const F4FS_LIGHTING_EXPOSURE_EXTRA_DATA: &str = "F4FS_LightingExposure";

fn fo76_luminance_values(spd: &IndexMap<String, NifValue>) -> Option<(Option<f32>, [f32; 3])> {
    let NifValue::Struct(luminance) = struct_get(spd, "Luminance")? else {
        return None;
    };
    let value = |name: &str| value_f64(struct_get(luminance, name)).map(|v| v as f32);
    Some((
        value("Lum Emittance"),
        [
            value("Exposure Offset")?,
            value("Final Exposure Min")?,
            value("Final Exposure Max")?,
        ],
    ))
}

fn f4fs_effect_exposure_tag(spd: &IndexMap<String, NifValue>) -> Option<String> {
    let (_, [offset, min, max]) = fo76_luminance_values(spd)?;
    // FO76's NO_EXPOSURE effect shaders skip the exposure multiply and output the authored
    // colour itself; a factor pinned to 1 is the F4FS equivalent.
    let no_exposure = shader_crc_array(struct_get(spd, "SF1"))
        .into_iter()
        .chain(shader_crc_array(struct_get(spd, "SF2")))
        .any(|crc| crc & 0xFFFF_FFFF == FO76_NO_EXPOSURE_SHADER_FLAG_CRC);
    Some(if no_exposure {
        "0 1 1".to_string()
    } else {
        format!("{offset} {min} {max}")
    })
}

fn f4fs_lighting_exposure_tag(spd: &IndexMap<String, NifValue>) -> Option<String> {
    let (lum, [offset, min, max]) = fo76_luminance_values(spd)?;
    let lum = lum?;
    Some(format!("{lum} {offset} {min} {max}"))
}

fn attach_f4fs_string_extra(nif: &mut NifFile, shader_id: usize, name: &str, value: String) {
    let mut fields = IndexMap::new();
    fields.insert("Name".to_string(), NifValue::String(name.to_string()));
    fields.insert("String Data".to_string(), NifValue::String(value));
    let extra_id = nif.add_block("NiStringExtraData", Some(fields));
    let shader = &mut nif.blocks[shader_id];
    let mut extra_ids = ref_array(shader.get_field("Extra Data List"));
    extra_ids.push(extra_id as i32);
    shader.set_field(
        "Num Extra Data List",
        NifValue::UInt(extra_ids.len() as u64),
    );
    shader.set_field(
        "Extra Data List",
        NifValue::Array(extra_ids.into_iter().map(NifValue::Ref).collect()),
    );
}

fn flatten_fo76_effect_shader(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut flattened = 0usize;
    let mut dropped_flags = 0usize;
    let mut cleared_remainders = 0usize;
    let mut exposure_tags = Vec::new();
    for (index, block) in nif.blocks.iter_mut().enumerate() {
        if block.type_name != "BSEffectShaderProperty" {
            continue;
        }
        let Some(spd) = shader_property_data(block) else {
            continue;
        };
        if let Some(tag) = f4fs_effect_exposure_tag(&spd) {
            exposure_tags.push((index, tag));
        }
        for key in [
            "UV Offset",
            "UV Scale",
            "Source Texture",
            "Texture Clamp Mode",
            "Lighting Influence",
            "Env Map Min LOD",
            "Unused Byte",
            "Falloff Start Angle",
            "Falloff Stop Angle",
            "Falloff Start Opacity",
            "Falloff Stop Opacity",
            "Base Color",
            "Base Color Scale",
            "Soft Falloff Depth",
            "Greyscale Texture",
            "Env Map Texture",
            "Normal Texture",
            "Env Mask Texture",
            "Environment Map Scale",
        ] {
            if let Some(value) =
                struct_get(&spd, key).filter(|value| !matches!(value, NifValue::Null))
            {
                block.set_field(key, value.clone());
            }
        }
        let (flags1, flags2, dropped) = translate_fo76_crc_fields(&spd);
        if struct_contains(&spd, "SF1")
            || struct_contains(&spd, "Num SF1")
            || struct_contains(&spd, "SF2")
            || struct_contains(&spd, "Num SF2")
        {
            block.set_field("Shader Flags 1", NifValue::UInt(flags1));
            block.set_field("Shader Flags 2", NifValue::UInt(flags2));
            dropped_flags += dropped;
        }
        block.fields.shift_remove("Shader Property Data");
        if !block.remainder.is_empty() {
            block.remainder.clear();
            cleared_remainders += 1;
        }
        flattened += 1;
    }
    let tagged = exposure_tags.len();
    for (shader_id, tag) in exposure_tags {
        attach_f4fs_string_extra(nif, shader_id, F4FS_EFFECT_EXPOSURE_EXTRA_DATA, tag);
    }
    if flattened > 0 {
        let mut msg = format!(
            "BSEffectShaderProperty: flattened {flattened} FO76 'Shader Property Data' nested struct(s) to FO4 top-level fields"
        );
        if tagged > 0 {
            msg.push_str(&format!(
                " (carried {tagged} luminance block(s) as {F4FS_EFFECT_EXPOSURE_EXTRA_DATA} extra data)"
            ));
        }
        if dropped_flags > 0 {
            msg.push_str(&format!(
                " (dropped {dropped_flags} FO76-only shader flag CRC(s))"
            ));
        }
        if cleared_remainders > 0 {
            msg.push_str(&format!(
                " (cleared {cleared_remainders} FO76 shader tail remainder(s))"
            ));
        }
        report.changes.push(msg);
    }
}

fn ensure_fo4_effect_shader_defaults(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut patched = 0usize;
    for block in nif.blocks.iter_mut() {
        if block.type_name != "BSEffectShaderProperty" {
            continue;
        }
        if block.get_field("Name").and_then(|value| match value {
            NifValue::String(name) => Some(name.trim_matches('\0').trim().is_empty()),
            _ => None,
        }) != Some(false)
        {
            continue;
        }

        let mut changed = false;
        changed |= set_missing_changed(block, "Shader Flags 1", NifValue::UInt(0x80000000));
        changed |= set_missing_changed(block, "Shader Flags 2", NifValue::UInt(0));
        changed |= set_missing_changed(block, "UV Offset", tex_coord([0.0, 0.0]));
        changed |= set_missing_changed(block, "UV Scale", tex_coord([1.0, 1.0]));
        changed |= set_missing_changed(block, "Source Texture", NifValue::String(String::new()));
        changed |= set_missing_changed(block, "Texture Clamp Mode", NifValue::UInt(3));
        changed |= set_missing_changed(block, "Lighting Influence", NifValue::UInt(255));
        changed |= set_missing_changed(block, "Env Map Min LOD", NifValue::UInt(0));
        changed |= set_missing_changed(block, "Unused Byte", NifValue::UInt(0));
        changed |= set_missing_changed(block, "Falloff Start Angle", NifValue::Float(1.0));
        changed |= set_missing_changed(block, "Falloff Stop Angle", NifValue::Float(1.0));
        changed |= set_missing_changed(block, "Falloff Start Opacity", NifValue::Float(1.0));
        changed |= set_missing_changed(block, "Falloff Stop Opacity", NifValue::Float(0.0));
        changed |= set_missing_changed(block, "Base Color", NifValue::Color4([1.0, 1.0, 1.0, 1.0]));
        changed |= set_missing_changed(block, "Base Color Scale", NifValue::Float(1.0));
        changed |= set_missing_changed(block, "Soft Falloff Depth", NifValue::Float(100.0));
        changed |= set_missing_changed(block, "Greyscale Texture", NifValue::String(String::new()));
        changed |= set_missing_changed(block, "Env Map Texture", NifValue::String(String::new()));
        changed |= set_missing_changed(block, "Normal Texture", NifValue::String(String::new()));
        changed |= set_missing_changed(block, "Env Mask Texture", NifValue::String(String::new()));
        changed |= set_missing_changed(block, "Environment Map Scale", NifValue::Float(1.0));
        if !block.remainder.is_empty() {
            block.remainder.clear();
            changed = true;
        }
        if changed {
            patched += 1;
        }
    }
    if patched > 0 {
        report.changes.push(format!(
            "BSEffectShaderProperty: filled FO4 defaults for {patched} external BGEM shader(s)"
        ));
    }
}

fn flatten_fo76_water_shader(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut flattened = 0usize;
    let mut dropped_flags = 0usize;
    let mut cleared_remainders = 0usize;
    for block in nif.blocks.iter_mut() {
        if block.type_name != "BSWaterShaderProperty" {
            continue;
        }

        dropped_flags += shader_crc_array(block.get_field("SF1")).len();
        dropped_flags += shader_crc_array(block.get_field("SF2")).len();
        let uv_offset =
            tex_coord_value(block.get_field("UV Offset")).unwrap_or_else(|| tex_coord([0.0, 0.0]));
        let uv_scale =
            tex_coord_value(block.get_field("UV Scale")).unwrap_or_else(|| tex_coord([1.0, 1.0]));
        let water_flags =
            value_u64(block.get_field("Water Shader Flags")).unwrap_or(FO4_WATER_SHADER_FLAGS);

        for key in ["Num SF1", "SF1", "Num SF2", "SF2", "Shader Property Data"] {
            block.fields.shift_remove(key);
        }
        block.set_field("Shader Flags 1", NifValue::UInt(FO4_WATER_SHADER_FLAGS_1));
        block.set_field("Shader Flags 2", NifValue::UInt(FO4_WATER_SHADER_FLAGS_2));
        block.set_field("UV Offset", uv_offset);
        block.set_field("UV Scale", uv_scale);
        block.set_field("Water Shader Flags", NifValue::UInt(water_flags));
        if !block.remainder.is_empty() {
            block.remainder.clear();
            cleared_remainders += 1;
        }
        flattened += 1;
    }
    if flattened > 0 {
        let mut msg = format!(
            "BSWaterShaderProperty: normalized {flattened} FO76 water shader block(s) to FO4 fields"
        );
        if dropped_flags > 0 {
            msg.push_str(&format!(
                " (dropped {dropped_flags} FO76-only water shader flag CRC(s))"
            ));
        }
        if cleared_remainders > 0 {
            msg.push_str(&format!(
                " (cleared {cleared_remainders} FO76 water shader tail remainder(s))"
            ));
        }
        report.changes.push(msg);
    }
}

// FO76's BSShaderType155 has no Parallax slot: Face/Skin/Hair Tint sit at 3/4/5 and Eye Envmap at 12, versus FO4's 4/5/6
// and 16. Copying the raw value types skin-tint shapes as FO4 Face Tint, so the writer drops the type-5-conditional Skin
// Tint Color.
fn fo76_shader_type_to_fo4(shader_type: u64) -> u64 {
    match shader_type {
        3 => 4,
        4 => 5,
        5 => 6,
        12 => 16,
        other => other,
    }
}

fn flatten_fo76_lighting_shader(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut flattened = 0usize;
    let mut dropped_flags = 0usize;
    let mut pbr_reweighted = 0usize;
    let mut cleared_remainders = 0usize;
    let mut types_renumbered = 0usize;
    let mut exposure_tags = Vec::new();
    for (index, block) in nif.blocks.iter_mut().enumerate() {
        if block.type_name != "BSLightingShaderProperty" {
            continue;
        }
        let Some(spd) = shader_property_data(block) else {
            continue;
        };
        // F4FS tags only shaders that name no material, as its own translator does.
        let names_material =
            string_field(block, "Name").is_some_and(|name| !name.trim().is_empty());
        if !names_material {
            if let Some(tag) = f4fs_lighting_exposure_tag(&spd) {
                exposure_tags.push((index, tag));
            }
        }
        let is_pbr = shader_crc_array(struct_get(&spd, "SF1")).contains(&FO76_PBR_SHADER_FLAG_CRC)
            || shader_crc_array(struct_get(&spd, "SF2")).contains(&FO76_PBR_SHADER_FLAG_CRC);
        for key in [
            "Shader Type",
            "UV Offset",
            "UV Scale",
            "Texture Set",
            "Emissive Color",
            "Emissive Multiple",
            "Root Material",
            "Texture Clamp Mode",
            "Alpha",
            "Refraction Strength",
            "Smoothness",
            "Specular Color",
            "Specular Strength",
            "Subsurface Rolloff",
            "Rimlight Power",
            "Backlight Power",
            "Grayscale to Palette Scale",
            "Fresnel Power",
            "Wetness",
            "Skin Tint Color",
            "Skin Tint Alpha",
            "Hair Tint Color",
            "Max Passes",
            "Scale",
            "Parallax Inner Layer Thickness",
            "Parallax Refraction Scale",
            "Parallax Inner Layer Texture Scale",
            "Parallax Envmap Strength",
            "Sparkle Parameters",
            "Eye Cubemap Scale",
            "Left Eye Reflection Center",
            "Right Eye Reflection Center",
        ] {
            if let Some(value) =
                struct_get(&spd, key).filter(|value| !matches!(value, NifValue::Null))
            {
                block.set_field(key, value.clone());
            }
        }
        if is_pbr {
            if let Some(smoothness) = value_f64(struct_get(&spd, "Smoothness"))
                .or_else(|| value_f64(block.get_field("Smoothness")))
            {
                block.set_field("Smoothness", NifValue::Float(smoothness.clamp(0.0, 1.0)));
                pbr_reweighted += 1;
            }
        }
        if let Some(shader_type) = value_u64(block.get_field("Shader Type")) {
            let mapped = fo76_shader_type_to_fo4(shader_type);
            if mapped != shader_type {
                block.set_field("Shader Type", NifValue::UInt(mapped));
                types_renumbered += 1;
            }
        }
        // FO76 stores the skin tint as a single Color4; FO4 serializes
        // Color3 + a separate Skin Tint Alpha float for the same 16 bytes.
        let fo76_skin_tint = match block.get_field("Skin Tint Color") {
            Some(NifValue::Color4(rgba)) | Some(NifValue::Vec4(rgba)) => Some(*rgba),
            _ => None,
        };
        if let Some([r, g, b, a]) = fo76_skin_tint {
            block.set_field("Skin Tint Color", NifValue::Color3([r, g, b]));
            block.set_field("Skin Tint Alpha", NifValue::Float(a as f64));
        }
        let (flags1, flags2, dropped) = translate_fo76_crc_fields(&spd);
        if struct_contains(&spd, "SF1")
            || struct_contains(&spd, "Num SF1")
            || struct_contains(&spd, "SF2")
            || struct_contains(&spd, "Num SF2")
        {
            block.set_field("Shader Flags 1", NifValue::UInt(flags1));
            block.set_field("Shader Flags 2", NifValue::UInt(flags2));
            dropped_flags += dropped;
        }
        block.fields.shift_remove("Shader Property Data");
        if !block.remainder.is_empty() {
            block.remainder.clear();
            cleared_remainders += 1;
        }
        flattened += 1;
    }
    let tagged = exposure_tags.len();
    for (shader_id, tag) in exposure_tags {
        attach_f4fs_string_extra(nif, shader_id, F4FS_LIGHTING_EXPOSURE_EXTRA_DATA, tag);
    }
    if flattened > 0 {
        let mut msg = format!(
            "BSLightingShaderProperty: flattened {flattened} FO76 'Shader Property Data' nested struct(s) to FO4 top-level fields"
        );
        if tagged > 0 {
            msg.push_str(&format!(
                " (carried {tagged} luminance block(s) as {F4FS_LIGHTING_EXPOSURE_EXTRA_DATA} extra data)"
            ));
        }
        if pbr_reweighted > 0 {
            msg.push_str(&format!(
                " ({pbr_reweighted} PBR material(s) kept in FO76 smoothness range)"
            ));
        }
        if types_renumbered > 0 {
            msg.push_str(&format!(
                " (renumbered {types_renumbered} FO76 shader type(s) to FO4 numbering)"
            ));
        }
        if dropped_flags > 0 {
            msg.push_str(&format!(
                " (dropped {dropped_flags} FO76-only shader flag CRC(s))"
            ));
        }
        if cleared_remainders > 0 {
            msg.push_str(&format!(
                " (cleared {cleared_remainders} FO76 shader tail remainder(s))"
            ));
        }
        report.changes.push(msg);
    }
}

fn shader_property_data(block: &NifBlock) -> Option<IndexMap<String, NifValue>> {
    match block.get_field("Shader Property Data")? {
        NifValue::Struct(fields) => Some(fields.clone()),
        _ => None,
    }
}

fn translate_fo76_crc_fields(spd: &IndexMap<String, NifValue>) -> (u64, u64, usize) {
    let (flags1_a, flags2_a, dropped_a) = translate_fo76_crc_flags(struct_get(spd, "SF1"));
    let (flags1_b, flags2_b, dropped_b) = translate_fo76_crc_flags(struct_get(spd, "SF2"));
    (
        flags1_a | flags1_b,
        flags2_a | flags2_b,
        dropped_a + dropped_b,
    )
}

fn struct_get<'a>(fields: &'a IndexMap<String, NifValue>, name: &str) -> Option<&'a NifValue> {
    fields.get(name).or_else(|| {
        fields
            .iter()
            .find(|(key, _)| key.split_once(':').map_or(key.as_str(), |(bare, _)| bare) == name)
            .map(|(_, value)| value)
    })
}

fn struct_contains(fields: &IndexMap<String, NifValue>, name: &str) -> bool {
    struct_get(fields, name).is_some()
}

fn translate_fo76_crc_flags(value: Option<&NifValue>) -> (u64, u64, usize) {
    let mut flags1 = 0u64;
    let mut flags2 = 0u64;
    let mut dropped = 0usize;
    for crc in shader_crc_array(value) {
        match fo76_crc_to_fo4_flag(crc) {
            Some((1, bit)) => flags1 |= 1u64 << bit,
            Some((2, bit)) => flags2 |= 1u64 << bit,
            _ => dropped += 1,
        }
    }
    (flags1, flags2, dropped)
}

fn shader_crc_array(value: Option<&NifValue>) -> Vec<u64> {
    match value {
        Some(NifValue::Array(items)) => items
            .iter()
            .filter_map(|item| value_u64(Some(item)))
            .collect(),
        Some(value) => value_u64(Some(value)).into_iter().collect(),
        None => Vec::new(),
    }
}

pub fn fo76_crc_to_fo4_flag(crc: u64) -> Option<(u8, u8)> {
    match crc & 0xFFFF_FFFF {
        3744563888 => Some((1, 1)),
        2333069810 => Some((1, 3)),
        442246519 => Some((1, 4)),
        2901038324 => Some((1, 5)),
        3980660124 => Some((1, 6)),
        2893749418 => Some((1, 7)),
        3448946507 => Some((1, 8)),
        1563274220 => Some((1, 9)),
        314919375 => Some((1, 10)),
        2548465567 => Some((1, 12)),
        1957349758 => Some((1, 15)),
        1264105798 => Some((1, 18)),
        1483897208 => Some((1, 21)),
        2262553490 => Some((1, 22)),
        3849131744 => Some((1, 26)),
        1576614759 => Some((1, 27)),
        2150459555 => Some((1, 29)),
        3503164976 => Some((1, 30)),
        1740048692 => Some((1, 31)),
        3166356979 => Some((2, 0)),
        2896726515 => Some((2, 2)),
        2994043788 => Some((2, 3)),
        759557230 => Some((2, 4)),
        348504749 => Some((2, 5)),
        2399422528 => Some((2, 6)),
        3196772338 => Some((2, 7)),
        2078326675 => Some((2, 17)),
        3473438218 => Some((2, 30)),
        _ => None,
    }
}

fn rewire_orphan_texture_sets(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let referenced: HashSet<usize> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSLightingShaderProperty")
        .filter_map(|block| field_ref(block, "Texture Set"))
        .filter(|id| *id >= 0)
        .map(|id| id as usize)
        .collect();
    let mut paired = HashSet::new();
    let mut linked = 0usize;
    let block_ids: Vec<usize> = nif.blocks.iter().map(|block| block.block_id).collect();
    for (index, block_id) in block_ids.iter().copied().enumerate() {
        let Some(texset) = nif.get_block(block_id) else {
            continue;
        };
        if texset.type_name != "BSShaderTextureSet" || referenced.contains(&block_id) {
            continue;
        }
        let mut target_shader_id = None;
        for prior_id in block_ids[..index].iter().rev().copied() {
            let Some(candidate) = nif.get_block(prior_id) else {
                continue;
            };
            if candidate.type_name != "BSLightingShaderProperty"
                || paired.contains(&candidate.block_id)
                || field_ref(candidate, "Texture Set").is_some_and(|id| id >= 0)
            {
                continue;
            }
            target_shader_id = Some(candidate.block_id);
            break;
        }
        if let Some(shader_id) = target_shader_id {
            if let Some(shader) = nif.blocks.get_mut(shader_id) {
                shader.set_field("Texture Set", NifValue::Ref(block_id as i32));
                paired.insert(shader_id);
                linked += 1;
            }
        }
    }
    if linked > 0 {
        report.changes.push(format!(
            "Linked {linked} orphan BSShaderTextureSet block(s) to BSLightingShaderProperty"
        ));
    }
}

fn propagate_texture_sets_by_material(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut material_texture_sets: HashMap<String, i32> = HashMap::new();
    for block in &nif.blocks {
        if block.type_name != "BSLightingShaderProperty" {
            continue;
        }
        let Some(texset_id) = valid_shader_texture_set_ref(nif, block) else {
            continue;
        };
        let Some(material) = shader_material_key(block) else {
            continue;
        };
        material_texture_sets.entry(material).or_insert(texset_id);
    }

    let mut propagated = 0usize;
    for block in nif.blocks.iter_mut() {
        if block.type_name != "BSLightingShaderProperty" {
            continue;
        }
        if field_ref(block, "Texture Set").is_some_and(|id| id >= 0) {
            continue;
        }
        let Some(material) = shader_material_key(block) else {
            continue;
        };
        let Some(texset_id) = material_texture_sets.get(&material).copied() else {
            continue;
        };
        block.set_field("Texture Set", NifValue::Ref(texset_id));
        propagated += 1;
    }

    if propagated > 0 {
        report.changes.push(format!(
            "BSLightingShaderProperty: propagated material texture sets to {propagated} shader(s)"
        ));
    }
}

fn valid_shader_texture_set_ref(nif: &NifFile, shader: &NifBlock) -> Option<i32> {
    let texset_id = field_ref(shader, "Texture Set").filter(|id| *id >= 0)?;
    let texset = nif.get_block(texset_id as usize)?;
    (texset.type_name == "BSShaderTextureSet").then_some(texset_id)
}

fn shader_material_key(block: &NifBlock) -> Option<String> {
    if block.type_name != "BSLightingShaderProperty" {
        return None;
    }
    let name = string_field(block, "Name")?;
    let canonical = canonical_material_path(&name).to_ascii_lowercase();
    canonical.ends_with(".bgsm").then_some(canonical)
}

// A tree, plant or grass mesh that needs FO4's vegetation shader path: a BSLeafAnimNode root, or any BSShaderTextureSet
// entry under `landscape/(grass|plants|trees)`.
fn nif_looks_like_vegetation(nif: &NifFile) -> bool {
    if nif
        .blocks
        .iter()
        .any(|b| b.type_name == "BSLeafAnimNode" || b.type_name == "BSTreeNode")
    {
        return true;
    }
    for block in &nif.blocks {
        if block.type_name != "BSShaderTextureSet" {
            continue;
        }
        if let Some(NifValue::Array(textures)) = block.get_field("Textures") {
            for tex in textures {
                if let NifValue::String(s) = tex {
                    let lower = s.to_ascii_lowercase().replace('\\', "/");
                    if lower.contains("landscape/grass/")
                        || lower.contains("landscape/plants/")
                        || lower.contains("landscape/trees/")
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn ensure_fo4_lighting_shader_defaults(
    nif: &mut NifFile,
    report: &mut ConvertFileReport,
    complete_existing: bool,
) {
    // Tree_Anim and Vertex_Colors are only valid when all shapes using the shader carry vertex colors; otherwise the CK
    // disables flutter animation and warns.
    let is_vegetation = nif_looks_like_vegetation(nif);
    let shader_vertex_color_counts = if is_vegetation {
        shader_vertex_color_counts(nif)
    } else {
        HashMap::new()
    };
    // Specular | Cast_Shadows | Own_Emit | ZBuffer_Test. Vanilla meshes with an external BGSM still keep linked texture slots
    // populated as fallback data.
    let default_sf1: u32 = 0x80400201;

    let mut patched = 0usize;
    let mut tail_patched = 0usize;
    let mut hair_type_patched = 0usize;
    for block in nif.blocks.iter_mut() {
        if block.type_name != "BSLightingShaderProperty" {
            continue;
        }
        if normalize_fo76_hair_tint_shader_type(block) {
            hair_type_patched += 1;
        }
        if ensure_fo4_lighting_shader_tail_fields(block) {
            tail_patched += 1;
        }
        if block.get_field("Name").and_then(|value| match value {
            NifValue::String(name) => Some(name.trim_matches('\0').trim().is_empty()),
            _ => None,
        }) != Some(false)
        {
            continue;
        }
        if !complete_existing
            && (block.get_field("Shader Flags 1").is_some()
                || block.get_field("Shader Flags 1:FO4").is_some())
        {
            continue;
        }
        let default_sf2: u32 = if is_vegetation {
            let mut flags = SLSF2_ZBUFFER_WRITE | SLSF2_DOUBLE_SIDED;
            if shader_all_referenced_shapes_have_vertex_colors(
                &shader_vertex_color_counts,
                block.block_id,
            ) {
                flags |= SLSF2_VERTEX_COLORS | SLSF2_TREE_ANIM;
            }
            flags
        } else {
            SLSF2_ZBUFFER_WRITE
        };

        set_missing(
            block,
            "Shader Type",
            NifValue::UInt(BSLSP_SHADER_TYPE_DEFAULT),
        );
        set_missing(block, "Shader Flags 1", NifValue::UInt(default_sf1 as u64));
        set_missing(block, "Shader Flags 2", NifValue::UInt(default_sf2 as u64));
        set_missing(block, "UV Offset", tex_coord([0.0, 0.0]));
        set_missing(block, "UV Scale", tex_coord([1.0, 1.0]));
        set_missing(block, "Texture Set", NifValue::Ref(-1));
        set_missing(block, "Emissive Color", NifValue::Color3([0.0, 0.0, 0.0]));
        set_missing(block, "Emissive Multiple", NifValue::Float(1.0));
        set_missing(block, "Root Material", NifValue::String(String::new()));
        set_missing(block, "Texture Clamp Mode", NifValue::UInt(3));
        set_missing(block, "Alpha", NifValue::Float(1.0));
        set_missing(block, "Refraction Strength", NifValue::Float(0.0));
        set_missing(block, "Smoothness", NifValue::Float(1.0));
        set_missing(block, "Specular Color", NifValue::Color3([1.0, 1.0, 1.0]));
        set_missing(block, "Specular Strength", NifValue::Float(1.0));
        set_missing(block, "Subsurface Rolloff", NifValue::Float(0.0));
        set_missing(block, "Rimlight Power", NifValue::Float(f32::MAX as f64));
        set_missing(block, "Backlight Power", NifValue::Float(0.0));
        set_missing(block, "Grayscale to Palette Scale", NifValue::Float(1.0));
        set_missing(block, "Fresnel Power", NifValue::Float(5.0));
        set_missing(block, "Wetness", default_fo4_wetness());
        patched += 1;
    }
    if patched > 0 {
        report.changes.push(format!(
            "BSLightingShaderProperty: filled FO4 defaults for {patched} external BGSM shader(s)"
        ));
    }
    if tail_patched > 0 {
        report.changes.push(format!(
            "BSLightingShaderProperty: normalized FO4 tail fields for {tail_patched} shader(s)"
        ));
    }
    if hair_type_patched > 0 {
        report.changes.push(format!(
            "BSLightingShaderProperty: normalized FO76 hair tint shader type for {hair_type_patched} shader(s)"
        ));
    }
}

fn shader_vertex_color_counts(nif: &NifFile) -> HashMap<usize, (usize, usize)> {
    let mut counts = HashMap::new();
    for block in &nif.blocks {
        if !is_bs_geometry_shape(block) {
            continue;
        }
        let Some(shader_id) = field_ref(block, "Shader Property").filter(|id| *id >= 0) else {
            continue;
        };
        let entry = counts.entry(shader_id as usize).or_insert((0usize, 0usize));
        entry.0 += 1;
        if shape_has_vertex_colors(block) {
            entry.1 += 1;
        }
    }
    counts
}

fn shader_all_referenced_shapes_have_vertex_colors(
    counts: &HashMap<usize, (usize, usize)>,
    shader_id: usize,
) -> bool {
    matches!(counts.get(&shader_id), Some((total, with_colors)) if *total > 0 && total == with_colors)
}

fn shape_has_vertex_colors(block: &NifBlock) -> bool {
    if value_u64(block.get_field("Vertex Desc"))
        .is_some_and(|desc| ((desc >> 44) & VF_VERTEX_COLORS as u64) != 0)
    {
        return true;
    }
    // Serialized vertices all decode with the colour field or all without it.
    if let Some((raw, layout)) = block.raw_vertex_data() {
        return raw.len() >= layout.stride() && layout.attributes & VF_VERTEX_COLORS as u64 != 0;
    }
    match block.get_field("Vertex Data") {
        Some(NifValue::Array(vertices)) => vertices.iter().any(
            |value| matches!(value, NifValue::Struct(fields) if fields.contains_key("Vertex Colors")),
        ),
        _ => false,
    }
}

fn set_missing(block: &mut NifBlock, name: &str, value: NifValue) {
    if block.get_field(name).is_none() {
        block.set_field(name, value);
    }
}

fn set_missing_changed(block: &mut NifBlock, name: &str, value: NifValue) -> bool {
    if block.get_field(name).is_none() {
        block.set_field(name, value);
        true
    } else {
        false
    }
}

fn ensure_fo4_lighting_shader_tail_fields(block: &mut NifBlock) -> bool {
    let mut changed = false;
    changed |= set_missing_changed(block, "Subsurface Rolloff", NifValue::Float(0.0));
    changed |= set_missing_changed(block, "Rimlight Power", NifValue::Float(f32::MAX as f64));
    changed |= set_missing_changed(block, "Backlight Power", NifValue::Float(0.0));
    changed |= set_missing_changed(block, "Grayscale to Palette Scale", NifValue::Float(1.0));
    changed |= set_missing_changed(block, "Fresnel Power", NifValue::Float(5.0));
    changed |= ensure_fo4_wetness_fields(block);
    changed |= ensure_fo4_lighting_shader_conditional_fields(block);
    if !block.remainder.is_empty() {
        block.remainder.clear();
        changed = true;
    }
    changed
}

fn normalize_fo76_hair_tint_shader_type(block: &mut NifBlock) -> bool {
    if value_u64(block.get_field("Shader Type")) != Some(BSLSP_SHADER_TYPE_SKIN_TINT)
        || !fo76_lighting_shader_looks_like_hair(block)
    {
        return false;
    }

    block.set_field("Shader Type", NifValue::UInt(BSLSP_SHADER_TYPE_HAIR_TINT));
    let mut changed = true;
    changed |= block.fields.shift_remove("Skin Tint Color").is_some();
    changed |= block.fields.shift_remove("Skin Tint Alpha").is_some();
    changed
}

fn fo76_lighting_shader_looks_like_hair(block: &NifBlock) -> bool {
    if block.get_field("Hair Tint Color").is_some() {
        return true;
    }

    ["Shader Flags 1", "Shader Flags 1:FO4"]
        .into_iter()
        .any(|field| flag_names_to_bits(block.fields.get(field), true) & SLSF1_HAIR != 0)
}

// FO4 BSLightingShaderProperty appends type-conditional fields after Wetness. The writer only emits fields present in the
// block map, so a flattened FO76 shader that lacks them serializes short and FO4 over-reads into the next block (CTD).
fn ensure_fo4_lighting_shader_conditional_fields(block: &mut NifBlock) -> bool {
    let Some(shader_type) = value_u64(block.get_field("Shader Type")) else {
        return false;
    };
    let mut changed = false;
    match shader_type {
        1 => {
            changed |= set_missing_changed(block, "Environment Map Scale", NifValue::Float(1.0));
            changed |=
                set_missing_changed(block, "Use Screen Space Reflections", NifValue::Bool(false));
            changed |=
                set_missing_changed(block, "Wetness Control: Use SSR", NifValue::Bool(false));
        }
        BSLSP_SHADER_TYPE_SKIN_TINT => {
            changed |=
                set_missing_changed(block, "Skin Tint Color", NifValue::Color3([1.0, 1.0, 1.0]));
            changed |= set_missing_changed(block, "Skin Tint Alpha", NifValue::Float(1.0));
        }
        BSLSP_SHADER_TYPE_HAIR_TINT => {
            changed |=
                set_missing_changed(block, "Hair Tint Color", NifValue::Color3([1.0, 1.0, 1.0]));
        }
        7 => {
            // Parallax Occ
            changed |= set_missing_changed(block, "Max Passes", NifValue::Float(4.0));
            changed |= set_missing_changed(block, "Scale", NifValue::Float(1.0));
        }
        11 => {
            // MultiLayer Parallax
            changed |= set_missing_changed(
                block,
                "Parallax Inner Layer Thickness",
                NifValue::Float(5.0),
            );
            changed |=
                set_missing_changed(block, "Parallax Refraction Scale", NifValue::Float(0.25));
            changed |= set_missing_changed(
                block,
                "Parallax Inner Layer Texture Scale",
                tex_coord([1.0, 1.0]),
            );
            changed |= set_missing_changed(block, "Parallax Envmap Strength", NifValue::Float(1.0));
        }
        14 => {
            // Sparkle Snow
            changed |= set_missing_changed(
                block,
                "Sparkle Parameters",
                NifValue::Vec4([0.0, 0.0, 0.0, 0.0]),
            );
        }
        16 => {
            changed |= set_missing_changed(block, "Eye Cubemap Scale", NifValue::Float(1.3));
            changed |= set_missing_changed(
                block,
                "Left Eye Reflection Center",
                NifValue::Vec3([0.0, 0.0, 0.0]),
            );
            changed |= set_missing_changed(
                block,
                "Right Eye Reflection Center",
                NifValue::Vec3([0.0, 0.0, 0.0]),
            );
        }
        _ => {}
    }
    changed
}

fn ensure_fo4_wetness_fields(block: &mut NifBlock) -> bool {
    let defaults = [
        "Spec Scale",
        "Spec Power",
        "Min Var",
        "Env Map Scale",
        "Fresnel Power",
        "Metalness",
    ];
    if let Some(NifValue::Struct(data)) = block.fields.get_mut("Wetness") {
        let mut changed = false;
        for key in defaults {
            if !data.contains_key(key) {
                data.insert(key.to_string(), NifValue::Float(-1.0));
                changed = true;
            }
        }
        return changed;
    }
    block.set_field("Wetness", default_fo4_wetness());
    true
}

fn default_fo4_wetness() -> NifValue {
    let mut data = IndexMap::new();
    for key in [
        "Spec Scale",
        "Spec Power",
        "Min Var",
        "Env Map Scale",
        "Fresnel Power",
        "Metalness",
    ] {
        data.insert(key.to_string(), NifValue::Float(-1.0));
    }
    NifValue::Struct(data)
}

fn remap_fo76_texture_slots(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let emissive_texture_sets = emissive_lighting_texture_sets(nif);
    let mut remapped_count = 0usize;
    let mut glow_remap = 0usize;
    let mut non_emissive_lighting_dropped = 0usize;
    for block in nif.blocks.iter_mut() {
        if block.type_name != "BSShaderTextureSet" {
            continue;
        }
        let textures = value_array(block.get_field("Textures"));
        if textures.len() <= FO4_TEXTURE_SLOT_COUNT {
            continue;
        }
        let mut remapped = vec![NifValue::String(String::new()); FO4_TEXTURE_SLOT_COUNT];
        for index in 0..FO4_TEXTURE_SLOT_COUNT.min(textures.len()) {
            if index == 9 {
                continue;
            }
            remapped[index] = textures[index].clone();
        }
        if textures.get(9).is_some_and(non_empty_texture)
            && !remapped.get(7).is_some_and(non_empty_texture)
        {
            remapped[7] = textures[9].clone();
        }
        if textures.get(10).is_some_and(non_empty_texture) {
            if emissive_texture_sets.contains(&block.block_id)
                && !remapped.get(2).is_some_and(non_empty_texture)
            {
                remapped[2] = textures[10].clone();
                glow_remap += 1;
            } else {
                non_emissive_lighting_dropped += 1;
            }
        }
        block.set_field("Textures", NifValue::Array(remapped));
        block.set_field(
            "Num Textures",
            NifValue::UInt(FO4_TEXTURE_SLOT_COUNT as u64),
        );
        remapped_count += 1;
    }

    if remapped_count > 0 {
        report.changes.push(format!(
            "BSShaderTextureSet: FO76 texture slot remap on {remapped_count} set(s) (slot 9 reflectivity -> slot 7 specular)"
        ));
    }
    if glow_remap > 0 {
        report.changes.push(format!(
            "BSShaderTextureSet: FO76 emissive lighting slot 10 -> FO4 glow slot 2 on {glow_remap} set(s)"
        ));
    }
    if non_emissive_lighting_dropped > 0 {
        report.changes.push(format!(
            "BSShaderTextureSet: dropped non-emissive FO76 lighting slot 10 on {non_emissive_lighting_dropped} set(s)"
        ));
    }
}

const FO4_FREE_SLOT_FOR_FO76_LIGHTING: usize = 8;

fn keep_fo76_pbr_texture_slots(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut kept = 0usize;
    for block in nif.blocks.iter_mut() {
        if block.type_name != "BSShaderTextureSet" {
            continue;
        }
        let textures = value_array(block.get_field("Textures"));
        if textures.len() <= FO4_TEXTURE_SLOT_COUNT {
            continue;
        }
        let mut placed = textures[..FO4_TEXTURE_SLOT_COUNT].to_vec();
        placed[FO4_FREE_SLOT_FOR_FO76_LIGHTING] = textures[10].clone();
        block.set_field("Textures", NifValue::Array(placed));
        block.set_field(
            "Num Textures",
            NifValue::UInt(FO4_TEXTURE_SLOT_COUNT as u64),
        );
        kept += 1;
    }
    if kept > 0 {
        report.changes.push(format!(
            "BSShaderTextureSet: kept FO76 _r in slot 9 and _l in slot 8 on {kept} set(s) for F4FS"
        ));
    }
}

fn normalize_external_bgem_shader_data_with_overrides(
    nif: &mut NifFile,
    source_material_dir: Option<&Path>,
    material_source_overrides: &HashMap<String, String>,
    report: &mut ConvertFileReport,
) {
    let shaders: Vec<(usize, String)> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSEffectShaderProperty")
        .filter_map(|block| {
            let material_path = string_field(block, "Name")?;
            material_path
                .to_ascii_lowercase()
                .ends_with(".bgem")
                .then_some((block.block_id, material_path))
        })
        .collect();

    let mut normalized = 0usize;
    for (shader_id, material_path) in shaders {
        let (source_material_path, _) =
            material_source_override_path(&material_path, material_source_overrides);
        let Some(material) = converted_source_bgem(&source_material_path, source_material_dir)
        else {
            continue;
        };
        let Some(shader) = nif.blocks.get_mut(shader_id) else {
            continue;
        };
        apply_bgem_to_effect_shader(shader, &material);
        normalized += 1;
    }

    if normalized > 0 {
        report.changes.push(format!(
            "BSEffectShaderProperty: normalized {normalized} external BGEM shader(s) from converted source material data"
        ));
    }
}

pub(crate) fn apply_bgem_to_effect_shader(shader: &mut NifBlock, material: &materials_native::bgem::BgemData) {
    for field in ["Shader Flags 1", "Shader Flags 1:FO4"] {
        sync_shader_flag(shader, field, SLSF1_USE_FALLOFF, material.FalloffEnabled);
        sync_shader_flag(
            shader,
            field,
            SLSF1_ENVIRONMENT_MAPPING,
            material.EnvironmentMapping == Some(true)
                || material.header.env_mapping == Some(true)
                || nonempty_material_texture(&material.EnvmapTexture),
        );
        sync_shader_flag(shader, field, SLSF1_SOFT_EFFECT, material.SoftEnabled);
        sync_shader_flag(
            shader,
            field,
            SLSF1_ZBUFFER_TEST,
            material.header.zbuffer_test,
        );
        sync_shader_flag(
            shader,
            field,
            SLSF1_DECAL,
            material.header.decal || material.header.decal_nofade,
        );
        sync_shader_flag(
            shader,
            field,
            SLSF1_DYNAMIC_DECAL,
            material.header.decal_nofade,
        );
    }
    for field in ["Shader Flags 2", "Shader Flags 2:FO4"] {
        sync_shader_flag(
            shader,
            field,
            SLSF2_ZBUFFER_WRITE as u64,
            material.header.zbuffer_write,
        );
        sync_shader_flag(
            shader,
            field,
            SLSF2_DOUBLE_SIDED as u64,
            material.header.two_sided,
        );
        sync_shader_flag(
            shader,
            field,
            SLSF2_EFFECT_LIGHTING,
            material.EffectLightingEnabled,
        );
    }

    shader.set_field(
        "UV Offset",
        tex_coord([material.header.u_offset, material.header.v_offset]),
    );
    shader.set_field(
        "UV Scale",
        tex_coord([material.header.u_scale, material.header.v_scale]),
    );
    shader.set_field(
        "Source Texture",
        NifValue::String(canonical_bgem_texture_path(&material.BaseTexture)),
    );
    shader.set_field(
        "Texture Clamp Mode",
        NifValue::UInt(texture_clamp_mode(
            material.header.tile_u,
            material.header.tile_v,
        )),
    );
    shader.set_field(
        "Lighting Influence",
        NifValue::UInt(
            (material.LightingInfluence.clamp(0.0, 1.0) * u8::MAX as f32).round() as u64,
        ),
    );
    shader.set_field(
        "Env Map Min LOD",
        NifValue::UInt(material.EnvmapMinLOD as u64),
    );
    shader.set_field(
        "Falloff Start Angle",
        NifValue::Float(material.FalloffStartAngle as f64),
    );
    shader.set_field(
        "Falloff Stop Angle",
        NifValue::Float(material.FalloffStopAngle as f64),
    );
    shader.set_field(
        "Falloff Start Opacity",
        NifValue::Float(material.FalloffStartOpacity as f64),
    );
    shader.set_field(
        "Falloff Stop Opacity",
        NifValue::Float(material.FalloffStopOpacity as f64),
    );
    shader.set_field(
        "Base Color",
        NifValue::Color4([
            material.BaseColor[0],
            material.BaseColor[1],
            material.BaseColor[2],
            material.header.alpha.clamp(0.0, 1.0),
        ]),
    );
    shader.set_field(
        "Base Color Scale",
        NifValue::Float(material.BaseColorScale as f64),
    );
    shader.set_field(
        "Soft Falloff Depth",
        NifValue::Float(material.SoftDepth as f64),
    );
    shader.set_field(
        "Greyscale Texture",
        NifValue::String(canonical_bgem_texture_path(&material.GrayscaleTexture)),
    );
    shader.set_field(
        "Env Map Texture",
        NifValue::String(canonical_bgem_texture_path(&material.EnvmapTexture)),
    );
    shader.set_field(
        "Normal Texture",
        NifValue::String(canonical_bgem_texture_path(&material.NormalTexture)),
    );
    shader.set_field(
        "Env Mask Texture",
        NifValue::String(canonical_bgem_texture_path(&material.EnvmapMaskTexture)),
    );
    shader.set_field(
        "Environment Map Scale",
        NifValue::Float(
            material
                .EnvironmentMappingMaskScale
                .or(material.header.env_mapping_mask_scale)
                .unwrap_or(1.0) as f64,
        ),
    );
}

fn converted_source_bgem(
    material_path: &str,
    source_material_dir: Option<&Path>,
) -> Option<materials_native::bgem::BgemData> {
    let (bytes, relative, _) = read_source_material(material_path, source_material_dir)?;
    let bgem = materials_native::bgem::parse(&bytes).ok()?;
    Some(materials_native::convert::downgrade_bgem(
        bgem,
        &relative,
        materials_native::convert::Game::Fo76,
        materials_native::convert::Game::Fo4,
    ))
}

fn canonical_bgem_texture_path(path: &str) -> String {
    if !nonempty_material_texture(path) {
        return String::new();
    }
    canonical_texture_path(path, "", "")
}

fn nonempty_material_texture(path: &str) -> bool {
    !path.trim_end_matches('\0').trim().is_empty()
}

fn texture_clamp_mode(tile_u: bool, tile_v: bool) -> u64 {
    match (tile_u, tile_v) {
        (false, false) => 0,
        (false, true) => 1,
        (true, false) => 2,
        (true, true) => 3,
    }
}

fn normalize_external_bgsm_shader_data_with_overrides(
    nif: &mut NifFile,
    source_material_dir: Option<&Path>,
    material_source_overrides: &HashMap<String, String>,
    report: &mut ConvertFileReport,
) {
    let shader_texture_sets: Vec<(usize, String, Option<usize>)> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSLightingShaderProperty")
        .filter(|block| shader_uses_external_bgsm(block))
        .filter_map(|block| {
            let material_path = string_field(block, "Name")?;
            Some((
                block.block_id,
                material_path,
                valid_shader_texture_set_ref(nif, block).map(|texset_id| texset_id as usize),
            ))
        })
        .collect();

    let mut shaders_normalized = 0usize;
    let mut texture_sets_normalized = 0usize;
    let mut texture_sets_created = 0usize;
    let mut glow_flags_set = 0usize;
    let mut non_emitting_shaders: HashSet<usize> = HashSet::new();
    let mut emissive_capable_shaders: HashSet<usize> = HashSet::new();
    for (shader_id, material_path, texset_id) in shader_texture_sets {
        let (source_material_path, source_overridden) =
            material_source_override_path(&material_path, material_source_overrides);
        let source_shader_flags =
            source_bgsm_shader_flags(&source_material_path, source_material_dir);
        let wants_glow_map = source_shader_flags.is_some_and(|flags| flags.glow_map);
        // An unreadable material is treated as emissive-capable so a missing
        // source never silently darkens a shader.
        if source_shader_flags.is_some_and(|flags| !flags.emits) {
            non_emitting_shaders.insert(shader_id);
        } else {
            emissive_capable_shaders.insert(shader_id);
        }
        let material_texture_paths =
            converted_source_bgsm_texture_paths(&source_material_path, source_material_dir);
        {
            let Some(shader) = nif.blocks.get_mut(shader_id) else {
                continue;
            };
            let mut shader_changed = false;
            // Own_Emit is part of FO4's external-BGSM baseline, including non-glowing vanilla rocks. A glow-emitting material also
            // needs the Glow Shader type (2) so FO4 selects the glow-map technique and masks the emittance by the glow texture.
            let desired_shader_type = if wants_glow_map {
                BSLSP_SHADER_TYPE_GLOW
            } else {
                BSLSP_SHADER_TYPE_DEFAULT
            };
            if value_u64(shader.get_field("Shader Type")) != Some(desired_shader_type) {
                shader.set_field("Shader Type", NifValue::UInt(desired_shader_type));
                shader_changed = true;
            }
            if clear_shader_flag(shader, "Shader Flags 1", SLSF1_ENVIRONMENT_MAPPING) {
                shader_changed = true;
            }
            if clear_shader_flag(shader, "Shader Flags 1:FO4", SLSF1_ENVIRONMENT_MAPPING) {
                shader_changed = true;
            }
            if let Some(flags) = source_shader_flags {
                for field in ["Shader Flags 1", "Shader Flags 1:FO4"] {
                    shader_changed |= sync_shader_flag(shader, field, SLSF1_DECAL, flags.decal);
                    shader_changed |=
                        sync_shader_flag(shader, field, SLSF1_DYNAMIC_DECAL, flags.dynamic_decal);
                }
                for field in ["Shader Flags 2", "Shader Flags 2:FO4"] {
                    shader_changed |= sync_shader_flag(
                        shader,
                        field,
                        SLSF2_DOUBLE_SIDED as u64,
                        flags.double_sided,
                    );
                }
            }
            for field in FO4_ENVIRONMENT_MAP_TYPE_FIELDS {
                if shader.fields.shift_remove(field).is_some() {
                    shader_changed = true;
                }
            }
            if let Some(clamp_mode) = external_bgsm_texture_clamp_mode(&source_material_path) {
                if value_u64(shader.get_field("Texture Clamp Mode")) != Some(clamp_mode) {
                    shader.set_field("Texture Clamp Mode", NifValue::UInt(clamp_mode));
                    shader_changed = true;
                }
            }
            shader_changed |= apply_external_bgsm_shader_baseline(shader);
            if wants_glow_map {
                let mut glow_set = set_shader_flag(shader, "Shader Flags 2", SLSF2_GLOW_MAP);
                glow_set |= set_shader_flag(shader, "Shader Flags 2:FO4", SLSF2_GLOW_MAP);
                if glow_set {
                    glow_flags_set += 1;
                    shader_changed = true;
                }
            } else {
                let mut cleared = clear_shader_flag(shader, "Shader Flags 2", SLSF2_GLOW_MAP);
                cleared |= clear_shader_flag(shader, "Shader Flags 2:FO4", SLSF2_GLOW_MAP);
                if cleared {
                    shader_changed = true;
                }
            }
            if shader_changed {
                shaders_normalized += 1;
            }
        }

        if let Some(texset_id) = texset_id {
            if let Some(texset) = nif.blocks.get_mut(texset_id) {
                if normalize_external_bgsm_texture_set(
                    texset,
                    &source_material_path,
                    wants_glow_map,
                    material_texture_paths.as_deref(),
                    source_overridden,
                ) {
                    texture_sets_normalized += 1;
                }
            }
            continue;
        }

        let Some(textures) = external_bgsm_fallback_textures(
            &source_material_path,
            wants_glow_map,
            material_texture_paths.as_deref(),
        ) else {
            continue;
        };
        let mut fields = IndexMap::new();
        fields.insert(
            "Num Textures".to_string(),
            NifValue::UInt(FO4_TEXTURE_SLOT_COUNT as u64),
        );
        fields.insert("Textures".to_string(), NifValue::Array(textures));
        let texset_id = nif.add_block("BSShaderTextureSet", Some(fields));
        if let Some(shader) = nif.blocks.get_mut(shader_id) {
            shader.set_field("Texture Set", NifValue::Ref(texset_id as i32));
            texture_sets_created += 1;
        }
    }

    if shaders_normalized > 0 {
        report.changes.push(format!(
            "BSLightingShaderProperty: normalized {shaders_normalized} external BGSM shader(s) to FO4 default shader path"
        ));
    }
    if texture_sets_normalized > 0 {
        report.changes.push(format!(
            "BSShaderTextureSet: normalized fallback texture slots for {texture_sets_normalized} external BGSM shader set(s)"
        ));
    }
    if texture_sets_created > 0 {
        report.changes.push(format!(
            "BSShaderTextureSet: created fallback texture slots for {texture_sets_created} external BGSM shader(s)"
        ));
    }
    if glow_flags_set > 0 {
        report.changes.push(format!(
            "BSLightingShaderProperty: set Glow_Map flag for {glow_flags_set} external BGSM shader(s) whose material emits a glow map"
        ));
    }

    let (controllers_neutralized, sequence_driven) = neutralize_dormant_emissive_controllers(
        nif,
        &non_emitting_shaders,
        &emissive_capable_shaders,
    );
    if controllers_neutralized > 0 {
        report.changes.push(format!(
            "BSLightingShaderPropertyColorController: pinned {controllers_neutralized} emissive colour interpolator(s) to black for shaders whose source BGSM disables emittance"
        ));
    }
    if sequence_driven > 0 {
        report.changes.push(format!(
            "BSLightingShaderPropertyColorController: {sequence_driven} dormant emissive controller(s) blend NiControllerSequence colours; their sequence interpolators were pinned instead"
        ));
    }
}

/// FO76 gates emittance on the BGSM (`EmitEnabled`), so a mesh can ship an emissive colour controller that never fires.
/// FO4 has no such gate once `Own_Emit` is on, so those controllers wake up and wash the surface. The interpolator is
/// pinned to constant black rather than deleting blocks, since renumbering would desync `NiControllerSequence` arrays.
fn neutralize_dormant_emissive_controllers(
    nif: &mut NifFile,
    non_emitting: &HashSet<usize>,
    emissive_capable: &HashSet<usize>,
) -> (usize, usize) {
    if non_emitting.is_empty() {
        return (0, 0);
    }
    const LSCC_EMISSIVE_COLOR: u64 = 1;

    let mut dormant: HashSet<usize> = HashSet::new();
    let mut in_use: HashSet<usize> = HashSet::new();
    let mut dormant_controllers: HashSet<usize> = HashSet::new();
    for block in nif.blocks.iter() {
        if block.type_name != "BSLightingShaderPropertyColorController"
            || value_u64(block.get_field("Controlled Color")) != Some(LSCC_EMISSIVE_COLOR)
        {
            continue;
        }
        let Some(interpolator) = field_ref(block, "Interpolator").filter(|id| *id >= 0) else {
            continue;
        };
        let target = field_ref(block, "Target").unwrap_or(-1);
        // An interpolator shared with any shader that may legitimately emit
        // stays untouched, even if another controller says it is dormant.
        if target >= 0
            && non_emitting.contains(&(target as usize))
            && !emissive_capable.contains(&(target as usize))
        {
            dormant.insert(interpolator as usize);
            dormant_controllers.insert(block.block_id);
        } else {
            in_use.insert(interpolator as usize);
        }
    }

    // A two-state activator's controller holds a NiBlendPoint3Interpolator; the
    // colour it shows comes from each NiControllerSequence's own interpolator.
    for sequence in nif.blocks.iter() {
        if sequence.type_name != "NiControllerSequence" {
            continue;
        }
        for entry in value_array(sequence.get_field("Controlled Blocks")) {
            let NifValue::Struct(fields) = entry else {
                continue;
            };
            let Some(interpolator) = value_ref(fields.get("Interpolator")).filter(|id| *id >= 0)
            else {
                continue;
            };
            let controller = value_ref(fields.get("Controller")).unwrap_or(-1);
            if controller >= 0 && dormant_controllers.contains(&(controller as usize)) {
                dormant.insert(interpolator as usize);
            } else {
                in_use.insert(interpolator as usize);
            }
        }
    }

    let mut neutralized = 0usize;
    let mut sequence_driven = 0usize;
    let mut candidates: Vec<usize> = dormant.difference(&in_use).copied().collect();
    candidates.sort_unstable();
    for id in candidates {
        let Some(block) = nif.blocks.get_mut(id) else {
            continue;
        };
        if block.type_name != "NiPoint3Interpolator" {
            sequence_driven += 1;
            continue;
        }
        block.set_field("Value", NifValue::Vec3([0.0; 3]));
        block.set_field("Data", NifValue::Ref(-1));
        neutralized += 1;
    }
    (neutralized, sequence_driven)
}

fn normalize_external_bgsm_texture_set(
    texset: &mut NifBlock,
    material_path: &str,
    wants_glow: bool,
    material_texture_paths: Option<&[(usize, String)]>,
    force_material_texture_paths: bool,
) -> bool {
    let original_len = value_array(texset.get_field("Textures")).len();
    let mut textures = value_array(texset.get_field("Textures"));
    let mut changed = original_len != FO4_TEXTURE_SLOT_COUNT
        || value_u64(texset.get_field("Num Textures")) != Some(FO4_TEXTURE_SLOT_COUNT as u64);
    textures.resize(FO4_TEXTURE_SLOT_COUNT, NifValue::String(String::new()));
    textures.truncate(FO4_TEXTURE_SLOT_COUNT);
    for texture in textures.iter_mut() {
        if !matches!(texture, NifValue::String(_)) {
            *texture = NifValue::String(String::new());
            changed = true;
        }
    }
    if let Some(fallbacks) = material_texture_paths {
        if textures.get(6).is_some_and(non_empty_texture) {
            textures[6] = NifValue::String(String::new());
            changed = true;
        }
        for (index, path) in fallbacks {
            if force_material_texture_paths || !textures.get(*index).is_some_and(non_empty_texture)
            {
                textures[*index] = NifValue::String(path.clone());
                changed = true;
            }
        }
    }
    if let Some(fallbacks) = external_bgsm_fallback_texture_paths(material_path) {
        for (index, path) in fallbacks {
            if !textures.get(index).is_some_and(non_empty_texture) {
                textures[index] = NifValue::String(path);
                changed = true;
            }
        }
    }
    if wants_glow {
        // Vanilla FO4 glow meshes bind the glow texture in slot 2 (named after the diffuse base, X_d -> X_g, which may differ
        // from the material name), so the glow map renders alongside the Glow_Map flag.
        if !textures.get(2).is_some_and(non_empty_texture) {
            if let Some(glow) = glow_slot_from_diffuse(&textures) {
                textures[2] = NifValue::String(glow);
                changed = true;
            }
        }
    } else if textures.get(2).is_some_and(non_empty_texture) {
        textures[2] = NifValue::String(String::new());
        changed = true;
    }
    texset.set_field(
        "Num Textures",
        NifValue::UInt(FO4_TEXTURE_SLOT_COUNT as u64),
    );
    texset.set_field("Textures", NifValue::Array(textures));
    changed
}

fn material_source_override_path(
    material_path: &str,
    material_source_overrides: &HashMap<String, String>,
) -> (String, bool) {
    let canonical = canonical_material_path(material_path);
    let key = canonical.replace('\\', "/").to_ascii_lowercase();
    match material_source_overrides.get(&key) {
        Some(source) => (canonical_material_path(source), true),
        None => (canonical, false),
    }
}

fn external_bgsm_fallback_textures(
    material_path: &str,
    wants_glow: bool,
    material_texture_paths: Option<&[(usize, String)]>,
) -> Option<Vec<NifValue>> {
    let mut textures = vec![NifValue::String(String::new()); FO4_TEXTURE_SLOT_COUNT];
    let mut populated = false;
    if let Some(fallbacks) = material_texture_paths {
        for (index, path) in fallbacks {
            textures[*index] = NifValue::String(path.clone());
            populated = true;
        }
    }
    for (index, path) in external_bgsm_fallback_texture_paths(material_path)? {
        if !textures.get(index).is_some_and(non_empty_texture) {
            textures[index] = NifValue::String(path);
            populated = true;
        }
    }
    if wants_glow {
        if let Some(glow) = glow_slot_from_diffuse(&textures) {
            textures[2] = NifValue::String(glow);
            populated = true;
        }
    }
    populated.then_some(textures)
}

fn glow_slot_from_diffuse(textures: &[NifValue]) -> Option<String> {
    let diffuse = match textures.first() {
        Some(NifValue::String(path)) => path.trim_end_matches('\0').trim(),
        _ => return None,
    };
    let stem_len = diffuse.to_ascii_lowercase().strip_suffix("_d.dds")?.len();
    Some(format!("{}_g.dds", &diffuse[..stem_len]))
}

fn external_bgsm_fallback_texture_paths(material_path: &str) -> Option<Vec<(usize, String)>> {
    let base = external_bgsm_texture_base_path(material_path)?;
    Some(vec![
        (0, format!("{base}_d.dds")),
        (1, format!("{base}_n.dds")),
        (7, format!("{base}_s.dds")),
    ])
}

fn external_bgsm_texture_base_path(material_path: &str) -> Option<String> {
    let material_path = canonical_material_path(material_path);
    let lower = material_path.to_ascii_lowercase();
    if !lower.ends_with(".bgsm") || lower.starts_with("materials\\template\\") {
        return None;
    }
    let without_extension = &material_path[..material_path.len() - ".bgsm".len()];
    let relative = without_extension.strip_prefix("Materials\\")?;
    Some(format!("textures\\{relative}"))
}

fn external_bgsm_texture_clamp_mode(material_path: &str) -> Option<u64> {
    let lower = canonical_material_path(material_path).to_ascii_lowercase();
    if lower.starts_with("materials\\landscape\\rocks\\") {
        return Some(TEX_CLAMP_MODE_CLAMP_S_CLAMP_T);
    }
    None
}

fn shader_uses_external_bgsm(block: &NifBlock) -> bool {
    if block.type_name != "BSLightingShaderProperty" {
        return false;
    }
    string_field(block, "Name").is_some_and(|name| {
        canonical_material_path(&name)
            .to_ascii_lowercase()
            .ends_with(".bgsm")
    })
}

/// `Own_Emit` is on every BGSM-backed lighting shader in vanilla FO4; the CK renders one without it flat pink.
pub fn apply_external_bgsm_shader_baseline(shader: &mut NifBlock) -> bool {
    let mut changed = set_shader_flag(shader, "Shader Flags 1", SLSF1_OWN_EMIT);
    changed |= set_shader_flag(shader, "Shader Flags 1:FO4", SLSF1_OWN_EMIT);
    changed
}

fn clear_shader_flag(block: &mut NifBlock, field: &str, flag: u64) -> bool {
    let Some(flags) = value_u64(block.get_field(field)) else {
        return false;
    };
    let updated = flags & !flag;
    if updated == flags {
        return false;
    }
    block.set_field(field, NifValue::UInt(updated));
    true
}

pub fn set_shader_flag(block: &mut NifBlock, field: &str, flag: u64) -> bool {
    let Some(flags) = value_u64(block.get_field(field)) else {
        return false;
    };
    let updated = flags | flag;
    if updated == flags {
        return false;
    }
    block.set_field(field, NifValue::UInt(updated));
    true
}

fn sync_shader_flag(block: &mut NifBlock, field: &str, flag: u64, enabled: bool) -> bool {
    if enabled {
        set_shader_flag(block, field, flag)
    } else {
        clear_shader_flag(block, field, flag)
    }
}

#[derive(Clone, Copy, Default)]
struct SourceBgsmShaderFlags {
    glow_map: bool,
    emits: bool,
    decal: bool,
    dynamic_decal: bool,
    double_sided: bool,
}

fn source_bgsm_shader_flags(
    material_path: &str,
    source_material_dir: Option<&Path>,
) -> Option<SourceBgsmShaderFlags> {
    let Some((bytes, relative, resolved)) =
        read_source_material(material_path, source_material_dir)
    else {
        return None;
    };
    let mut bgsm = materials_native::bgsm::parse(&bytes).ok()?;
    materials_native::convert::drop_unlit_fo76_emission(
        &mut bgsm,
        &relative,
        &resolved,
        materials_native::convert::Game::Fo76,
        materials_native::convert::Game::Fo4,
    );
    let glow_map = materials_native::convert::source_bgsm_enables_fo4_glowmap(&bgsm, &relative);
    Some(SourceBgsmShaderFlags {
        glow_map,
        emits: materials_native::convert::source_bgsm_emits_in_fo4(&bgsm, &relative),
        decal: bgsm.header.decal || bgsm.header.decal_nofade,
        dynamic_decal: bgsm.header.decal_nofade,
        double_sided: bgsm.header.two_sided,
    })
}

fn converted_source_bgsm_texture_paths(
    material_path: &str,
    source_material_dir: Option<&Path>,
) -> Option<Vec<(usize, String)>> {
    let (bytes, relative, resolved) = read_source_material(material_path, source_material_dir)?;
    let mut bgsm = materials_native::bgsm::parse(&bytes).ok()?;
    materials_native::convert::repair_missing_fo76_smoothspec_from_specular(
        &mut bgsm,
        &resolved,
        materials_native::convert::Game::Fo76,
        materials_native::convert::Game::Fo4,
    );
    materials_native::convert::drop_unlit_fo76_emission(
        &mut bgsm,
        &relative,
        &resolved,
        materials_native::convert::Game::Fo76,
        materials_native::convert::Game::Fo4,
    );
    let converted = materials_native::convert::downgrade_bgsm(
        bgsm,
        &relative,
        materials_native::convert::Game::Fo76,
        materials_native::convert::Game::Fo4,
    );
    let mut paths = Vec::new();
    push_bgsm_texture_slot(&mut paths, 0, &converted.DiffuseTexture);
    push_bgsm_texture_slot(&mut paths, 1, &converted.NormalTexture);
    push_bgsm_texture_slot(
        &mut paths,
        2,
        converted.GlowTexture.as_deref().unwrap_or_default(),
    );
    push_bgsm_texture_slot(&mut paths, 7, &converted.SmoothSpecTexture);
    (!paths.is_empty()).then_some(paths)
}

fn push_bgsm_texture_slot(paths: &mut Vec<(usize, String)>, slot: usize, path: &str) {
    let clean = path.trim_end_matches('\0').trim();
    if clean.is_empty() {
        return;
    }
    paths.push((slot, canonical_texture_path(clean, "", "")));
}

fn read_source_material(
    material_path: &str,
    source_material_dir: Option<&Path>,
) -> Option<(Vec<u8>, String, PathBuf)> {
    let Some(dir) = source_material_dir else {
        return None;
    };
    let relative = canonical_material_path(material_path)
        .replace('\\', "/")
        .to_ascii_lowercase();
    let resolved = dir.join(&relative);
    let bytes = source_vfs::read(&resolved).ok()?;
    Some((bytes, relative, resolved))
}

/// FO4 type-gated shader flags: each reads a member that only its shader type's
/// BSLightingShaderMaterial subclass allocates (past the 192-byte base).
pub const FO4_TYPE_GATED_SHADER_FLAGS: [(&str, u64, u64, &str); 5] = [
    ("Shader Flags 1", SLSF1_ENVIRONMENT_MAPPING, BSLSP_SHADER_TYPE_ENVIRONMENT_MAP, "Environment_Mapping"),
    ("Shader Flags 1", 1 << 17, 16, "Eye_Environment_Mapping"),
    ("Shader Flags 1", SLSF1_SKIN_TINT, BSLSP_SHADER_TYPE_SKIN_TINT, "Skin_Tint"),
    ("Shader Flags 2", SLSF2_GLOW_MAP, BSLSP_SHADER_TYPE_GLOW, "Glow_Map"),
    ("Shader Flags 2", 1 << 24, 11, "Multi_Layer_Parallax"),
];

// FO4 gates render setup on the Environment_Mapping flag but picks the material subclass from Shader Type, so they must
// agree: only type 1 allocates the envTexture member, and an env-flagged type-0 shader crashes on cell load. A mismatch
// drops flags with no data to promote. `keep_env_without_cubemap` promotes env shaders even with an empty slot 4.
fn normalize_fo4_type_gated_shader_flags(
    nif: &mut NifFile,
    report: &mut ConvertFileReport,
    keep_env_without_cubemap: bool,
) {
    let mut clear_ids = Vec::new();
    let mut promote_ids = Vec::new();
    for block in &nif.blocks {
        if block.type_name != "BSLightingShaderProperty" {
            continue;
        }
        let flags = value_u64(block.get_field("Shader Flags 1")).unwrap_or(0);
        if flags & SLSF1_ENVIRONMENT_MAPPING == 0 {
            continue;
        }
        let has_cubemap = keep_env_without_cubemap
            || field_ref(block, "Texture Set")
            .filter(|id| *id >= 0)
            .and_then(|id| nif.get_block(id as usize))
            .is_some_and(|texset| {
                texset.type_name == "BSShaderTextureSet"
                    && value_array(texset.get_field("Textures"))
                        .get(4)
                        .is_some_and(non_empty_texture)
            });
        match value_u64(block.get_field("Shader Type")) {
            Some(BSLSP_SHADER_TYPE_ENVIRONMENT_MAP) if has_cubemap => {}
            Some(BSLSP_SHADER_TYPE_DEFAULT) if has_cubemap => promote_ids.push(block.block_id),
            // No cubemap to reflect, or a more specific type (glow, skin tint) whose technique outranks the reflection:
            // drop the flag instead.
            _ => clear_ids.push(block.block_id),
        }
    }

    let mut cleared = 0usize;
    for shader_id in clear_ids {
        let Some(shader) = nif.blocks.get_mut(shader_id) else {
            continue;
        };
        let flags = value_u64(shader.get_field("Shader Flags 1")).unwrap_or(0);
        let updated = flags & !SLSF1_ENVIRONMENT_MAPPING;
        if updated == flags {
            continue;
        }
        shader.set_field("Shader Flags 1", NifValue::UInt(updated));
        if shader.fields.contains_key("Shader Flags 1:FO4") {
            shader
                .fields
                .insert("Shader Flags 1:FO4".to_string(), NifValue::UInt(updated));
        }
        if value_u64(shader.get_field("Shader Type")) == Some(BSLSP_SHADER_TYPE_ENVIRONMENT_MAP) {
            shader.set_field("Shader Type", NifValue::UInt(BSLSP_SHADER_TYPE_DEFAULT));
        }
        cleared += 1;
    }

    let mut promoted = 0usize;
    for shader_id in promote_ids {
        let Some(shader) = nif.blocks.get_mut(shader_id) else {
            continue;
        };
        shader.set_field(
            "Shader Type",
            NifValue::UInt(BSLSP_SHADER_TYPE_ENVIRONMENT_MAP),
        );
        // Type 1 turns on the schema's cond-gated tail; without the defaults
        // the block would serialize short.
        ensure_fo4_lighting_shader_conditional_fields(shader);
        promoted += 1;
    }

    if cleared > 0 {
        report.changes.push(format!(
            "BSLightingShaderProperty: cleared Environment_Mapping on {cleared} shader(s) without FO4 cubemap texture"
        ));
    }
    if promoted > 0 {
        report.changes.push(format!(
            "BSLightingShaderProperty: promoted {promoted} env-mapped shader(s) to FO4 Environment Map shader type"
        ));
    }

    let mut gated_cleared = 0usize;
    for shader in &mut nif.blocks {
        if shader.type_name != "BSLightingShaderProperty" {
            continue;
        }
        let shader_type = value_u64(shader.get_field("Shader Type")).unwrap_or(0);
        for (field, flag, required_type, _) in &FO4_TYPE_GATED_SHADER_FLAGS[1..] {
            if shader_type == *required_type {
                continue;
            }
            if clear_shader_flag(shader, field, *flag) {
                gated_cleared += 1;
            }
            clear_shader_flag(shader, &format!("{field}:FO4"), *flag);
        }
    }
    if gated_cleared > 0 {
        report.changes.push(format!(
            "BSLightingShaderProperty: cleared {gated_cleared} type-gated flag(s) on shaders of another shader type"
        ));
    }
}

fn emissive_lighting_texture_sets(nif: &NifFile) -> HashSet<usize> {
    let mut texture_sets = HashSet::new();
    for block in &nif.blocks {
        if block.type_name != "BSLightingShaderProperty" || !lighting_shader_uses_emissive(block) {
            continue;
        }
        if let Some(texset_id) = field_ref(block, "Texture Set").filter(|id| *id >= 0) {
            texture_sets.insert(texset_id as usize);
        }
    }
    texture_sets
}

fn lighting_shader_uses_emissive(block: &NifBlock) -> bool {
    let flags1 = value_u64(block.get_field("Shader Flags 1")).unwrap_or(0);
    let flags2 = value_u64(block.get_field("Shader Flags 2")).unwrap_or(0);
    if flags1 & (1u64 << 22) != 0 || flags1 & (1u64 << 29) != 0 || flags2 & (1u64 << 6) != 0 {
        return true;
    }
    let multiple = value_f64(block.get_field("Emissive Multiple")).unwrap_or(0.0);
    if multiple <= 0.0 {
        return false;
    }
    vec3_value(block.get_field("Emissive Color"))
        .is_some_and(|color| color.iter().any(|channel| *channel > 0.0))
}

fn non_empty_texture(value: &NifValue) -> bool {
    matches!(value, NifValue::String(path) if !path.trim_matches('\0').trim().is_empty())
}

fn convert_fo76_havok_blobs(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut converted = 0usize;
    let mut failed = 0usize;
    let mut skipped_np_collision = 0usize;
    let np_collision_physics = np_collision_physics_block_ids(nif);
    for block in nif.blocks.iter_mut() {
        if !matches!(
            block.type_name.as_str(),
            "bhkPhysicsSystem" | "bhkRagdollSystem"
        ) {
            continue;
        }
        if block.type_name == "bhkPhysicsSystem" && np_collision_physics.contains(&block.block_id) {
            skipped_np_collision += 1;
            continue;
        }
        let Some(binary_data) = block.get_field("Binary Data").cloned() else {
            continue;
        };
        let bytes = match crate::cloth::byte_array_to_bytes(&binary_data) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            Ok(_) => continue,
            Err(error) => {
                failed += 1;
                report.warnings.push(format!(
                    "Havok blobs: skipped {} block {} Binary Data ({error})",
                    block.type_name, block.block_id
                ));
                continue;
            }
        };
        let outcome =
            havok_native::api::havok_convert_bytes(&bytes, "fo4").map_err(|e| e.to_string());
        match outcome {
            Ok(out) => {
                block.set_field("Binary Data", crate::cloth::bytes_to_byte_array(&out));
                converted += 1;
            }
            Err(error) => {
                failed += 1;
                report.warnings.push(format!(
                    "Havok blobs: failed to convert {} block {} Binary Data ({error})",
                    block.type_name, block.block_id
                ));
            }
        }
    }
    if converted > 0 {
        report.changes.push(format!(
            "Havok blobs: converted {converted} embedded FO76 blob(s) to FO4"
        ));
    }
    if skipped_np_collision > 0 {
        report.changes.push(format!(
            "Havok blobs: skipped {skipped_np_collision} regenerated NP collision blob(s)"
        ));
    }
    if converted == 0 && failed > 0 {
        report.warnings.push(format!(
            "Havok blobs: {failed} embedded FO76 blob(s) could not be converted"
        ));
    }
}

/// Vanilla FO4 bakes FaceGeom main hair from its BGSM: flow-mapped 1-bit materials as Glow Shader + Own_Emit/Glow_Map (flow
/// map in slot 2), other 1-bit hair as Default with Anisotropic_Lighting, `FacialHair` beards without it. FO76's loose-hair
/// "Hair Tint" shader renders wrongly baked, so those shapes are rewritten; hairlines and normal-less 8-bit parts stay.
fn normalize_facegen_hair_shaders(nif: &mut NifFile, report: &mut ConvertFileReport) {
    if !nif_is_facegen(nif) {
        return;
    }
    let shape_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| is_bs_geometry_shape(block))
        .map(|block| block.block_id)
        .collect();

    let mut targets: Vec<(usize, usize, Option<usize>, BakedHairShader)> = Vec::new();
    for shape_id in shape_ids {
        let Some(shape) = nif.get_block(shape_id) else {
            continue;
        };
        let Some(shader_id) = field_ref(shape, "Shader Property")
            .filter(|id| *id >= 0)
            .map(|id| id as usize)
        else {
            continue;
        };
        let alpha_id = field_ref(shape, "Alpha Property")
            .filter(|id| *id >= 0)
            .map(|id| id as usize);
        let Some(shader) = nif.get_block(shader_id) else {
            continue;
        };
        if shader.type_name != "BSLightingShaderProperty" {
            continue;
        }
        let flags1 = value_u64(shader.get_field("Shader Flags 1")).unwrap_or(0);
        // Main hair only: Hair flag set and not a decal. The hairline decal renders correctly as Hair Tint.
        if flags1 & SLSF1_HAIR == 0 || flags1 & SLSF1_DECAL != 0 {
            continue;
        }
        let Some(texset_id) = field_ref(shader, "Texture Set")
            .filter(|id| *id >= 0)
            .map(|id| id as usize)
        else {
            continue;
        };
        let Some(style) = nif.get_block(texset_id).and_then(baked_hair_shader) else {
            continue;
        };
        targets.push((shader_id, texset_id, alpha_id, style));
    }
    if targets.is_empty() {
        return;
    }

    let (mut glow, mut default) = (0usize, 0usize);
    for (shader_id, texset_id, alpha_id, style) in targets {
        if let Some(shader) = nif.blocks.get_mut(shader_id) {
            let flags1 = value_u64(shader.get_field("Shader Flags 1")).unwrap_or(0)
                | SLSF1_SPECULAR
                | SLSF1_OWN_EMIT;
            let flags2 = value_u64(shader.get_field("Shader Flags 2")).unwrap_or(0)
                | SLSF2_DOUBLE_SIDED as u64
                | SLSF2_VERTEX_COLORS as u64
                | SLSF2_TRANSFORM_CHANGED;
            let (shader_type, flags1, flags2) = match style {
                BakedHairShader::Glow { .. } => {
                    (BSLSP_SHADER_TYPE_GLOW, flags1, flags2 | SLSF2_GLOW_MAP)
                }
                BakedHairShader::Default => (
                    BSLSP_SHADER_TYPE_DEFAULT,
                    (flags1 | SLSF1_CAST_SHADOWS) & !SLSF1_HAIR,
                    (flags2 | SLSF2_ZBUFFER_WRITE as u64 | SLSF2_ANISOTROPIC_LIGHTING)
                        & !SLSF2_GLOW_MAP,
                ),
                BakedHairShader::Beard => (
                    BSLSP_SHADER_TYPE_DEFAULT,
                    flags1 & !SLSF1_HAIR,
                    (flags2 | SLSF2_ZBUFFER_WRITE as u64) & !SLSF2_GLOW_MAP,
                ),
            };
            shader.set_field("Shader Type", NifValue::UInt(shader_type));
            shader.set_field("Shader Flags 1", NifValue::UInt(flags1));
            if shader.fields.contains_key("Shader Flags 1:FO4") {
                shader
                    .fields
                    .insert("Shader Flags 1:FO4".to_string(), NifValue::UInt(flags1));
            }
            shader.set_field("Shader Flags 2", NifValue::UInt(flags2));
            if shader.fields.contains_key("Shader Flags 2:FO4") {
                shader
                    .fields
                    .insert("Shader Flags 2:FO4".to_string(), NifValue::UInt(flags2));
            }
        }
        if let Some(texset) = nif.blocks.get_mut(texset_id) {
            normalize_facegen_hair_texture_set(texset, style);
        }
        let threshold = match style {
            BakedHairShader::Glow { .. } => {
                glow += 1;
                FO4_HAIR_ALPHA_THRESHOLD
            }
            BakedHairShader::Beard => {
                default += 1;
                FO4_HAIR_ALPHA_THRESHOLD
            }
            BakedHairShader::Default => {
                default += 1;
                FO4_DEFAULT_HAIR_ALPHA_THRESHOLD
            }
        };
        if let Some(alpha) = alpha_id.and_then(|id| nif.blocks.get_mut(id)) {
            alpha.set_field("Flags", NifValue::UInt(FO4_HAIR_ALPHA_FLAGS));
            alpha.set_field("Threshold", NifValue::UInt(threshold));
        }
    }
    report.changes.push(format!(
        "FaceGeom hair: normalized {glow} baked-hair shape(s) to the FO4 Glow Shader convention \
         and {default} to the FO4 Default hair convention"
    ));
}

/// A FaceGen head's texture set names the NPC's own FaceCustomization maps, as vanilla does: `<id>_d`, `<id>_msn` (slot 1)
/// and `<id>_s` (slot 7). FO76 also binds the race head's `_r`, which converts to a duplicate `BaseMaleHead_s.dds` that
/// over-completes the CK's face texture batch, so cell loads hang in `BSFaceGenUtils::PrepareHeadPartForShaders`.
fn normalize_facegen_head_texture_sets(nif: &mut NifFile, report: &mut ConvertFileReport) {
    if !nif_is_facegen(nif) {
        return;
    }
    let mut heads = 0usize;
    for block in nif
        .blocks
        .iter_mut()
        .filter(|block| block.type_name == "BSShaderTextureSet")
    {
        let mut slots = value_array(block.get_field("Textures"));
        let diffuse = match slots.first() {
            Some(NifValue::String(value))
                if value.to_ascii_lowercase().contains("facecustomization") =>
            {
                value.clone()
            }
            _ => continue,
        };
        if slots.len() < FO4_TEXTURE_SLOT_COUNT {
            slots.resize(FO4_TEXTURE_SLOT_COUNT, NifValue::String(String::new()));
        }
        slots[1] = NifValue::String(retarget_texture_suffix(&diffuse, "_msn"));
        slots[7] = NifValue::String(retarget_texture_suffix(&diffuse, "_s"));
        block.set_field("Num Textures", NifValue::UInt(slots.len() as u64));
        block.set_field("Textures", NifValue::Array(slots));
        heads += 1;
    }
    if heads > 0 {
        report.changes.push(format!(
            "FaceGeom head: {heads} texture set(s) bound to the NPC's own _msn/_s"
        ));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BakedHairShader {
    /// Flow-mapped 1-bit hair; `specular` is the vanilla BGSM's specular file.
    Glow {
        specular: &'static str,
    },
    Default,
    Beard,
}

/// Vanilla `hairshort_lgrad_1bit` / `hairlong_lgrad_1bit` / `wig_lgrad_1bit` BGSMs are the only hair materials with a glow
/// (flow) texture. FO4 ships no `HairShort01_s`, so the short-hair specular is `Hair03_s` as in the BGSM.
const FO4_GLOW_HAIR_DIFFUSES: &[(&str, &str)] = &[
    ("hairshort01grayscale_d.dds", "Hair03_s.dds"),
    ("hairlong01grayscale_d.dds", "HairLong01_s.dds"),
];

fn baked_hair_shader(texset: &NifBlock) -> Option<BakedHairShader> {
    let slots = value_array(texset.get_field("Textures"));
    let slot = |index: usize| match slots.get(index) {
        Some(NifValue::String(value)) => value.as_str(),
        _ => "",
    };
    hair_texture_base(slot(1))?;
    let diffuse = slot(0).rsplit(['\\', '/']).next().unwrap_or("");
    if diffuse.to_ascii_lowercase().starts_with("facialhair") {
        return Some(BakedHairShader::Beard);
    }
    // FO76 facegen often binds `HairShort01Grayscale_g`; FO4 only ships `_d`.
    let diffuse = retarget_texture_suffix(diffuse, "_d");
    Some(
        FO4_GLOW_HAIR_DIFFUSES
            .iter()
            .find(|(name, _)| diffuse.eq_ignore_ascii_case(name))
            .map_or(BakedHairShader::Default, |(_, specular)| {
                BakedHairShader::Glow { specular }
            }),
    )
}

fn nif_is_facegen(nif: &NifFile) -> bool {
    nif.blocks.iter().any(|block| {
        block.type_name == "NiNode"
            && string_field(block, "Name")
                .is_some_and(|name| name.trim_end_matches('\0') == "BSFaceGenNiNodeSkinned")
    })
}

/// Rewrites a baked-hair texture set to the vanilla slot convention: slot 3 = `HairColor_LGrad_d` colour gradient (FO76
/// converts it to a bogus `_g` glow map), slot 2 = flow for Glow hair and empty otherwise, slot 7 = specular. Slots 0/1
/// convert correctly.
fn normalize_facegen_hair_texture_set(texset: &mut NifBlock, style: BakedHairShader) {
    let mut slots = value_array(texset.get_field("Textures"));
    if slots.len() < FO4_TEXTURE_SLOT_COUNT {
        slots.resize(FO4_TEXTURE_SLOT_COUNT, NifValue::String(String::new()));
    }
    let slot_str = |slots: &[NifValue], index: usize| -> String {
        match slots.get(index) {
            Some(NifValue::String(value)) => value.clone(),
            _ => String::new(),
        }
    };

    let palette = slot_str(&slots, 3);
    slots[3] = NifValue::String(if palette.is_empty() {
        FO4_HAIR_PALETTE.to_string()
    } else {
        retarget_texture_suffix(&palette, "_d")
    });

    // FO76 carries a `_f` flow for every hair, but FO4 only binds one on Glow hair.
    if let Some(base) = hair_texture_base(&slot_str(&slots, 1)) {
        let specular = slot_str(&slots, 7);
        let missing_specular =
            specular.is_empty() || specular.to_ascii_lowercase().contains("default");
        match style {
            BakedHairShader::Glow { specular } => {
                slots[0] = NifValue::String(retarget_texture_suffix(&slot_str(&slots, 0), "_d"));
                if slot_str(&slots, 2).is_empty() {
                    slots[2] = NifValue::String(format!("{base}_f.dds"));
                }
                if missing_specular {
                    let dir_len = base.rfind(['\\', '/']).map_or(0, |index| index + 1);
                    slots[7] = NifValue::String(format!("{}{specular}", &base[..dir_len]));
                }
            }
            BakedHairShader::Default | BakedHairShader::Beard => {
                slots[2] = NifValue::String(String::new());
                if missing_specular {
                    slots[7] = NifValue::String(format!("{base}_s.dds"));
                }
            }
        }
    }

    texset.set_field(
        "Num Textures",
        NifValue::UInt(FO4_TEXTURE_SLOT_COUNT as u64),
    );
    texset.set_field("Textures", NifValue::Array(slots));
}

fn retarget_texture_suffix(path: &str, suffix: &str) -> String {
    let (stem, ext) = match path.rfind('.') {
        Some(dot) => (&path[..dot], &path[dot..]),
        None => (path, ""),
    };
    match stem.rfind('_') {
        Some(underscore) => format!("{}{}{}", &stem[..underscore], suffix, ext),
        None => format!("{stem}{suffix}{ext}"),
    }
}

fn hair_texture_base(normal_path: &str) -> Option<String> {
    let dot = normal_path.to_ascii_lowercase().rfind(".dds")?;
    let stem = &normal_path[..dot];
    let underscore = stem.rfind('_')?;
    stem[underscore..]
        .eq_ignore_ascii_case("_n")
        .then(|| stem[..underscore].to_string())
}

fn convert_fo76_cloth_blobs(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let cloth_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSClothExtraData")
        .map(|block| block.block_id)
        .collect();
    if cloth_ids.is_empty() {
        return;
    }

    let facegen = nif_is_facegen(nif);
    let mut converted = 0usize;
    let mut remove_ids = HashSet::new();
    for block_id in cloth_ids {
        if facegen {
            remove_ids.insert(block_id);
            continue;
        }
        let Some(binary_data) = nif
            .get_block(block_id)
            .and_then(|block| block.get_field("Binary Data"))
            .cloned()
        else {
            remove_ids.insert(block_id);
            report.warnings.push(format!(
                "Havok cloth: BSClothExtraData block {block_id} has no Binary Data"
            ));
            continue;
        };
        let source = match crate::cloth::byte_array_to_bytes(&binary_data) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            Ok(_) => {
                remove_ids.insert(block_id);
                report.warnings.push(format!(
                    "Havok cloth: BSClothExtraData block {block_id} has empty Binary Data"
                ));
                continue;
            }
            Err(error) => {
                remove_ids.insert(block_id);
                report.warnings.push(format!(
                    "Havok cloth: BSClothExtraData block {block_id} Binary Data is invalid ({error})"
                ));
                continue;
            }
        };
        let conversion = match havok_native::api::havok_convert_bytes_report(&source, "fo4") {
            Ok(conversion) => conversion,
            Err(error) => {
                remove_ids.insert(block_id);
                report.warnings.push(format!(
                    "Havok cloth: BSClothExtraData block {block_id} could not be converted to FO4 ({error})"
                ));
                continue;
            }
        };
        if let Err(error) = validate_fo4_cloth_blob(&conversion.bytes) {
            remove_ids.insert(block_id);
            report.warnings.push(format!(
                "Havok cloth: BSClothExtraData block {block_id} produced invalid FO4 cloth ({error})"
            ));
            continue;
        }
        for warning in conversion.warnings {
            report.warnings.push(format!(
                "Havok cloth: BSClothExtraData block {block_id}: {warning}"
            ));
        }
        if let Some(block) = nif.blocks.get_mut(block_id) {
            block.set_field(
                "Binary Data",
                crate::cloth::bytes_to_byte_array(&conversion.bytes),
            );
            converted += 1;
        }
    }

    if converted > 0 {
        report.changes.push(format!(
            "Havok cloth: converted {converted} embedded FO76 cloth blob(s) to validated FO4 packfiles"
        ));
    }
    if !remove_ids.is_empty() {
        let removed_count = remove_ids.len();
        let detached_refs = detach_extra_data_refs(nif, &remove_ids);
        remove_blocks(nif, remove_ids);
        report.warnings.push(format!(
            "Havok cloth: stripped {removed_count} FO76 BSClothExtraData block(s) that could not be emitted safely for FO4"
        ));
        if detached_refs > 0 {
            report.changes.push(format!(
                "Havok cloth: detached {detached_refs} extra-data reference(s)"
            ));
        }
    }
    if !nif
        .blocks
        .iter()
        .any(|block| block.type_name == "BSClothExtraData")
    {
        fold_fo76_cloth_skin_bones(nif, report);
    }
}

/// FO76 collision-query proxy blobs have no FO4 RTTI entry; one surviving block fails the whole FO4 file load.
fn strip_fo76_collision_query_proxies(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let proxy_ids: HashSet<usize> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSCollisionQueryProxyExtraData")
        .map(|block| block.block_id)
        .collect();
    if proxy_ids.is_empty() {
        return;
    }
    let removed_count = proxy_ids.len();
    let detached_refs = detach_extra_data_refs(nif, &proxy_ids);
    remove_blocks(nif, proxy_ids);
    report.changes.push(format!(
        "Removed {removed_count} FO76 BSCollisionQueryProxyExtraData block(s) (detached {detached_refs} extra-data reference(s))"
    ));
}

/// Every shared FO76 backpack layout says `Prn` = `Chest`, but 21 of the skins' own layouts say nothing and FO76 still
/// hangs them from the chest. FO4 attaches an addon without `Prn` at the actor root, so those backpacks would sit at the
/// hips.
fn parent_fo76_backpack_layout_to_chest(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let is_layout = nif.blocks.iter().any(|block| {
        block.type_name == "BSConnectPoint::Parents"
            && matches!(block.get_field("Connect Points"), Some(NifValue::Array(points)) if points.iter().any(|point| {
                matches!(point, NifValue::Struct(fields) if matches!(fields.get("Name"), Some(NifValue::String(name)) if name == "P-BackpackMod"))
            }))
    });
    let has_parent = nif.blocks.iter().any(|block| {
        block.type_name == "NiStringExtraData" && matches!(block.get_field("Name"), Some(NifValue::String(name)) if name.trim_end_matches('\0').eq_ignore_ascii_case("Prn"))
    });
    let root = nif.header.footer_roots.first().and_then(|r| usize::try_from(*r).ok()).filter(|r| *r < nif.blocks.len()).unwrap_or(0);
    if !is_layout || has_parent || nif.blocks.is_empty() {
        return;
    }
    let mut fields = IndexMap::new();
    fields.insert("Name".to_string(), NifValue::String("Prn".to_string()));
    fields.insert("String Data".to_string(), NifValue::String("Chest".to_string()));
    let prn = nif.add_block("NiStringExtraData", Some(fields)) as i32;
    let mut extras = match nif.blocks[root].get_field("Extra Data List") {
        Some(NifValue::Array(list)) => list.clone(),
        _ => Vec::new(),
    };
    extras.push(NifValue::Ref(prn));
    nif.blocks[root].set_field("Num Extra Data List", NifValue::UInt(extras.len() as u64));
    nif.blocks[root].set_field("Extra Data List", NifValue::Array(extras));
    nif.blocks[root].original_bytes = None;
    nif.rebuild_header();
    report.changes.push("Parented an FO76 backpack layout without Prn to Chest".to_string());
}

fn strip_fo76_cloth_blobs(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let cloth_ids: HashSet<usize> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSClothExtraData")
        .map(|block| block.block_id)
        .collect();
    if cloth_ids.is_empty() {
        return;
    }

    let removed_count = cloth_ids.len();
    let detached_refs = detach_extra_data_refs(nif, &cloth_ids);
    remove_blocks(nif, cloth_ids);
    report.changes.push(format!(
        "Havok cloth: stripped {removed_count} BSClothExtraData block(s) for a static model variant"
    ));
    if detached_refs > 0 {
        report.changes.push(format!(
            "Havok cloth: detached {detached_refs} extra-data reference(s)"
        ));
    }
    fold_fo76_cloth_skin_bones(nif, report);
}

fn validate_fo4_cloth_blob(blob: &[u8]) -> Result<(), String> {
    let format =
        havok_native::api::hkx_detect_format_full(blob).map_err(|error| error.to_string())?;
    if format.kind != "packfile" || format.version != "hk_2014.1.0-r1" {
        return Err(format!(
            "expected hk_2014.1.0-r1 packfile, got {} {}",
            format.kind, format.version
        ));
    }
    let summary = havok_native::api::hkx_class_summary(blob).map_err(|error| error.to_string())?;
    if !summary.has_cloth_data {
        return Err("converted packfile has no hclClothData".to_string());
    }
    let validation = havok_native::api::cloth_validate(blob).map_err(|error| error.to_string())?;
    let validation: serde_json::Value =
        serde_json::from_str(&validation).map_err(|error| error.to_string())?;
    if validation.get("valid").and_then(serde_json::Value::as_bool) != Some(true) {
        return Err("cloth validation reported errors".to_string());
    }
    Ok(())
}

fn normalize_fo76_headwear_segments(nif: &mut NifFile, report: &mut ConvertFileReport) {
    if nif_is_facegen(nif) {
        return;
    }

    let shape_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSSubIndexTriShape")
        .filter(|block| shape_has_skin(block))
        .filter(|block| shape_is_head_only_skinned(nif, block))
        .filter(|block| segment_data_has_user_index(block, 32))
        .map(|block| block.block_id)
        .collect();
    if shape_ids.is_empty() {
        return;
    }

    let mut changed_shapes = 0usize;
    let mut changed_entries = 0usize;
    for shape_id in shape_ids {
        let Some(shape) = nif.blocks.get_mut(shape_id) else {
            continue;
        };
        let changed = remap_segment_data_user_index(shape, 32, 30);
        if changed == 0 {
            continue;
        }
        changed_shapes += 1;
        changed_entries += changed;
    }

    if changed_entries > 0 {
        report.changes.push(format!(
            "FO76 headwear segments: remapped {changed_entries} segment user-index entry/entries from 32 to 30 across {changed_shapes} shape(s)"
        ));
    }
}

/// FO76 segments unskinned meshes too (backpacks, jetpacks). FO4 reads that table when it rebuilds a worn mesh's index
/// buffer after a save load and draws missing and stray triangles; a re-equip doesn't. Vanilla FO4 unsegmented meshes keep
/// every triangle in the last of four segments.
fn unsegment_fo76_static_sub_index_shapes(nif: &mut NifFile, report: &mut ConvertFileReport) {
    const UNSEGMENTED_COUNT: u64 = 4;
    let mut changed = 0usize;
    for shape in nif
        .blocks
        .iter_mut()
        .filter(|block| block.type_name == "BSSubIndexTriShape" && !shape_has_skin(block))
    {
        let primitives = value_u64(shape.get_field("Num Primitives"))
            .or_else(|| value_u64(shape.get_field("Num Triangles")))
            .unwrap_or(0);
        let segment = |primitives: u64| {
            NifValue::Struct(IndexMap::from([
                ("Start Index".to_string(), NifValue::UInt(0)),
                ("Num Primitives".to_string(), NifValue::UInt(primitives)),
                ("Parent Array Index".to_string(), NifValue::UInt(0xFFFF_FFFF)),
                ("Num Sub Segments".to_string(), NifValue::UInt(0)),
                ("Sub Segment".to_string(), NifValue::Array(Vec::new())),
            ]))
        };
        let mut segments: Vec<NifValue> = (1..UNSEGMENTED_COUNT).map(|_| segment(0)).collect();
        segments.push(segment(primitives));
        let segments = NifValue::Array(segments);
        if shape.get_field("Segment") == Some(&segments)
            && value_u64(shape.get_field("Total Segments")) == Some(UNSEGMENTED_COUNT)
            && shape.get_field("Segment Data").is_none()
        {
            continue;
        }
        shape.set_field("Num Segments", NifValue::UInt(UNSEGMENTED_COUNT));
        shape.set_field("Total Segments", NifValue::UInt(UNSEGMENTED_COUNT));
        shape.set_field("Segment", segments);
        shape.fields.shift_remove("Segment Data");
        shape.original_bytes = None;
        shape.original_content_hash = None;
        changed += 1;
    }
    if changed > 0 {
        report.changes.push(format!(
            "FO76 unskinned segmented shapes: {changed} shape(s) reset to the unsegmented FO4 layout"
        ));
    }
}

fn shape_is_head_only_skinned(nif: &NifFile, shape: &NifBlock) -> bool {
    let Some(skin_id) = shape_skin_id(shape) else {
        return false;
    };
    let Some(skin) = nif.get_block(skin_id) else {
        return false;
    };
    let bone_refs = ref_array(skin.get_field("Bones"));
    if bone_refs.is_empty() {
        return false;
    }

    let mut has_head_bone = false;
    for bone_ref in bone_refs {
        let Some(bone) = (bone_ref >= 0)
            .then_some(bone_ref as usize)
            .and_then(|id| nif.get_block(id))
        else {
            return false;
        };
        let Some(name) = string_field(bone, "Name") else {
            return false;
        };
        if !is_headwear_skin_bone_name(&name) {
            return false;
        }
        has_head_bone |= is_headwear_anchor_bone_name(&name);
    }
    has_head_bone
}

fn shape_skin_id(shape: &NifBlock) -> Option<usize> {
    field_ref(shape, "Skin")
        .or_else(|| field_ref(shape, "Skin Instance"))
        .filter(|id| *id >= 0)
        .map(|id| id as usize)
}

fn is_headwear_skin_bone_name(name: &str) -> bool {
    let name = name.trim_end_matches('\0').to_ascii_lowercase();
    is_headwear_anchor_bone_name(&name)
        || name.starts_with("neck")
        || matches!(
            name.as_str(),
            "chest"
                | "chest_skin"
                | "chest_rear_skin"
                | "lbreast_skin"
                | "rbreast_skin"
                | "larm_collarbone"
                | "larm_collarbone_skin"
                | "rarm_collarbone"
                | "rarm_collarbone_skin"
        )
}

fn is_headwear_anchor_bone_name(name: &str) -> bool {
    let name = name.trim_end_matches('\0').to_ascii_lowercase();
    matches!(name.as_str(), "head" | "head_skin")
}

fn segment_data_has_user_index(shape: &NifBlock, user_index: u64) -> bool {
    let Some(NifValue::Struct(fields)) = shape.get_field("Segment Data") else {
        return false;
    };
    let Some(NifValue::Array(entries)) = fields.get("Per Segment Data") else {
        return false;
    };
    entries.iter().any(|entry| match entry {
        NifValue::Struct(fields) => value_u64(fields.get("User Index")) == Some(user_index),
        _ => false,
    })
}

fn remap_segment_data_user_index(shape: &mut NifBlock, from: u64, to: u64) -> usize {
    let Some(mut segment_data) = shape.get_field("Segment Data").cloned() else {
        return 0;
    };
    let changed = remap_user_index_in_segment_data(&mut segment_data, from, to);
    if changed > 0 {
        shape.set_field("Segment Data", segment_data);
    }
    changed
}

fn remap_user_index_in_segment_data(segment_data: &mut NifValue, from: u64, to: u64) -> usize {
    let NifValue::Struct(fields) = segment_data else {
        return 0;
    };
    let Some(NifValue::Array(entries)) = fields.get_mut("Per Segment Data") else {
        return 0;
    };

    let mut changed = 0usize;
    for entry in entries {
        let NifValue::Struct(fields) = entry else {
            continue;
        };
        if value_u64(fields.get("User Index")) != Some(from) {
            continue;
        }
        fields.insert("User Index".to_string(), NifValue::UInt(to));
        changed += 1;
    }
    changed
}

struct ClothBoneFoldPlan {
    skin_id: usize,
    data_id: Option<usize>,
    old_to_new: Vec<usize>,
    kept_bones: Vec<NifValue>,
    kept_bone_list: Option<Vec<NifValue>>,
    dropped_count: usize,
}

fn fold_fo76_cloth_skin_bones(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let cloth_node_ids = collect_fo76_cloth_node_ids(nif);
    if cloth_node_ids.is_empty() {
        return;
    }

    let skin_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSSkin::Instance")
        .map(|block| block.block_id)
        .collect();
    let mut plans = Vec::new();
    let mut skipped_all_cloth = 0usize;
    for skin_id in skin_ids {
        match build_cloth_bone_fold_plan(nif, skin_id, &cloth_node_ids) {
            Some(plan) => plans.push(plan),
            None => {
                if skin_has_only_cloth_bones(nif, skin_id, &cloth_node_ids) {
                    skipped_all_cloth += 1;
                }
            }
        }
    }

    let mut changed_instances = 0usize;
    let mut dropped_bones = 0usize;
    let mut changed_vertices = 0usize;
    for plan in plans {
        changed_vertices += fold_shape_vertex_bones_for_skin(nif, plan.skin_id, &plan.old_to_new);
        apply_cloth_bone_fold_plan(nif, &plan);
        changed_instances += 1;
        dropped_bones += plan.dropped_count;
    }

    if changed_instances > 0 {
        report.changes.push(format!(
            "Havok cloth: folded {dropped_bones} cloth skin bone(s) across {changed_instances} skin instance(s), remapped {changed_vertices} weighted vertex/vertices"
        ));
    }
    if skipped_all_cloth > 0 {
        report.warnings.push(format!(
            "Havok cloth: left {skipped_all_cloth} all-cloth skin instance(s) unchanged; no non-cloth bone was available"
        ));
    }

    let remaining_skin_refs = collect_skin_bone_ref_ids(nif);
    let remove_ids: HashSet<usize> = cloth_node_ids
        .into_iter()
        .filter(|id| !remaining_skin_refs.contains(id))
        .collect();
    if remove_ids.is_empty() {
        return;
    }
    let removed_count = remove_ids.len();
    detach_child_refs(nif, &remove_ids);
    remove_blocks(nif, remove_ids);
    report.changes.push(format!(
        "Havok cloth: removed {removed_count} unsupported cloth bone node(s)"
    ));
}

fn collect_fo76_cloth_node_ids(nif: &NifFile) -> HashSet<usize> {
    nif.blocks
        .iter()
        .filter(|block| is_fo76_cloth_bone_block(block))
        .map(|block| block.block_id)
        .collect()
}

fn is_fo76_cloth_bone_block(block: &NifBlock) -> bool {
    block.type_name == "NiNode"
        && string_field(block, "Name").is_some_and(|name| is_fo76_cloth_bone_name(&name))
}

fn is_fo76_cloth_bone_name(name: &str) -> bool {
    let n = name.trim_end_matches('\0').to_ascii_lowercase();
    if n.starts_with("cloth_bone") {
        return true;
    }
    // FO76 cloth-sim rigs also use "<part>_Cloth<NN>" and "Cloth_<part><NN>".
    // Match indexed sim bones while leaving nodes like "Clothing" alone.
    n.find("cloth").is_some_and(|pos| {
        let suffix = &n[pos + "cloth".len()..];
        if suffix.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return true;
        }
        let mut chars = suffix.chars();
        chars.next() == Some('_')
            && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.next().is_some_and(|c| c.is_ascii_digit())
    })
}

fn build_cloth_bone_fold_plan(
    nif: &NifFile,
    skin_id: usize,
    cloth_node_ids: &HashSet<usize>,
) -> Option<ClothBoneFoldPlan> {
    let skin = nif.get_block(skin_id)?;
    let bones = value_array(skin.get_field("Bones"));
    if bones.is_empty() {
        return None;
    }

    let bone_refs: Vec<Option<usize>> = bones
        .iter()
        .map(|value| value_ref(Some(value)).and_then(|id| (id >= 0).then_some(id as usize)))
        .collect();
    let mut keep_old = Vec::with_capacity(bone_refs.len());
    let mut kept_old_indices = Vec::new();
    let mut dropped_count = 0usize;
    for (index, bone_ref) in bone_refs.iter().enumerate() {
        let drop = bone_ref.is_some_and(|id| cloth_node_ids.contains(&id));
        keep_old.push(!drop);
        if drop {
            dropped_count += 1;
        } else {
            kept_old_indices.push(index);
        }
    }
    if dropped_count == 0 || kept_old_indices.is_empty() {
        return None;
    }

    let mut old_to_new = vec![0usize; bones.len()];
    let mut kept_bones = Vec::with_capacity(kept_old_indices.len());
    for (new_index, old_index) in kept_old_indices.iter().copied().enumerate() {
        old_to_new[old_index] = new_index;
        kept_bones.push(bones[old_index].clone());
    }

    let data_id = field_ref(skin, "Data")
        .filter(|id| *id >= 0)
        .map(|id| id as usize);
    let translations = data_id
        .and_then(|id| bone_data_translations(nif, id, bones.len()))
        .unwrap_or_else(|| vec![None; bones.len()]);
    for old_index in 0..bones.len() {
        if keep_old[old_index] {
            continue;
        }
        let replacement_old = nearest_kept_bone(old_index, &kept_old_indices, &translations)
            .unwrap_or(kept_old_indices[0]);
        old_to_new[old_index] = old_to_new[replacement_old];
    }

    let kept_bone_list = data_id.and_then(|id| {
        let bone_list = nif.get_block(id)?.get_field("Bone List")?;
        let NifValue::Array(items) = bone_list else {
            return None;
        };
        if items.len() != bones.len() {
            return None;
        }
        Some(
            kept_old_indices
                .iter()
                .map(|index| items[*index].clone())
                .collect(),
        )
    });

    Some(ClothBoneFoldPlan {
        skin_id,
        data_id,
        old_to_new,
        kept_bones,
        kept_bone_list,
        dropped_count,
    })
}

fn skin_has_only_cloth_bones(
    nif: &NifFile,
    skin_id: usize,
    cloth_node_ids: &HashSet<usize>,
) -> bool {
    let Some(skin) = nif.get_block(skin_id) else {
        return false;
    };
    let bones = value_array(skin.get_field("Bones"));
    !bones.is_empty()
        && bones.iter().all(|value| {
            value_ref(Some(value))
                .and_then(|id| (id >= 0).then_some(id as usize))
                .is_some_and(|id| cloth_node_ids.contains(&id))
        })
}

fn bone_data_translations(
    nif: &NifFile,
    data_id: usize,
    expected_count: usize,
) -> Option<Vec<Option<[f32; 3]>>> {
    let data = nif.get_block(data_id)?;
    let NifValue::Array(bone_list) = data.get_field("Bone List")? else {
        return None;
    };
    if bone_list.len() != expected_count {
        return None;
    }
    Some(
        bone_list
            .iter()
            .map(|value| match value {
                NifValue::Struct(fields) => vec3_value(fields.get("Translation")),
                _ => None,
            })
            .collect(),
    )
}

fn nearest_kept_bone(
    old_index: usize,
    kept_old_indices: &[usize],
    translations: &[Option<[f32; 3]>],
) -> Option<usize> {
    let source = translations.get(old_index).copied().flatten()?;
    kept_old_indices
        .iter()
        .copied()
        .filter_map(|index| {
            translations
                .get(index)
                .copied()
                .flatten()
                .map(|target| (index, distance_squared(source, target)))
        })
        .min_by(|left, right| {
            left.1
                .partial_cmp(&right.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(index, _)| index)
}

fn distance_squared(left: [f32; 3], right: [f32; 3]) -> f32 {
    let dx = left[0] - right[0];
    let dy = left[1] - right[1];
    let dz = left[2] - right[2];
    dx * dx + dy * dy + dz * dz
}

fn fold_shape_vertex_bones_for_skin(
    nif: &mut NifFile,
    skin_id: usize,
    old_to_new: &[usize],
) -> usize {
    let shape_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| {
            field_ref(block, "Skin") == Some(skin_id as i32)
                || field_ref(block, "Skin Instance") == Some(skin_id as i32)
        })
        .map(|block| block.block_id)
        .collect();
    let mut changed_vertices = 0usize;
    for shape_id in shape_ids {
        if let Some(shape) = nif.blocks.get_mut(shape_id) {
            changed_vertices += fold_shape_vertex_bones(shape, old_to_new);
        }
    }
    changed_vertices
}

fn fold_shape_vertex_bones(shape: &mut NifBlock, old_to_new: &[usize]) -> usize {
    let serialized = shape.inflate_geometry();
    let changed_vertices = fold_decoded_shape_vertex_bones(shape, old_to_new);
    // An untouched shape goes back to its bytes; a changed one stays decoded, as later steps saw it before.
    if let Some(serialized) = serialized.filter(|_| changed_vertices == 0) {
        shape.restore_raw_geometry(serialized);
    }
    changed_vertices
}

fn fold_decoded_shape_vertex_bones(shape: &mut NifBlock, old_to_new: &[usize]) -> usize {
    let Some(NifValue::Array(vertices)) = shape.get_field("Vertex Data").cloned() else {
        return 0;
    };

    let mut changed_vertices = 0usize;
    let mut updated_vertices = Vec::with_capacity(vertices.len());
    for vertex in vertices {
        let mut fields = match vertex {
            NifValue::Struct(fields) => fields,
            other => {
                updated_vertices.push(other);
                continue;
            }
        };
        let indices = value_array(fields.get("Bone Indices"));
        let weights = value_array(fields.get("Bone Weights"));
        if indices.is_empty() || weights.is_empty() {
            updated_vertices.push(NifValue::Struct(fields));
            continue;
        }

        let slot_count = indices.len().max(weights.len());
        let mut merged: BTreeMap<usize, f64> = BTreeMap::new();
        let mut changed = false;
        for slot in 0..slot_count {
            let old_index = indices.get(slot).and_then(value_usize).unwrap_or(0);
            let weight = value_f64(weights.get(slot)).unwrap_or(0.0);
            if weight <= 0.0 {
                continue;
            }
            let new_index = old_to_new.get(old_index).copied().unwrap_or(old_index);
            if new_index != old_index {
                changed = true;
            }
            *merged.entry(new_index).or_insert(0.0) += weight;
        }

        if changed {
            let (new_indices, new_weights) = compact_weight_slots(merged, slot_count);
            fields.insert("Bone Indices".to_string(), NifValue::Array(new_indices));
            fields.insert("Bone Weights".to_string(), NifValue::Array(new_weights));
            changed_vertices += 1;
        }
        updated_vertices.push(NifValue::Struct(fields));
    }

    if changed_vertices > 0 {
        shape.set_field("Vertex Data", NifValue::Array(updated_vertices));
    }
    changed_vertices
}

fn compact_weight_slots(
    merged: BTreeMap<usize, f64>,
    slot_count: usize,
) -> (Vec<NifValue>, Vec<NifValue>) {
    let mut pairs: Vec<(usize, f64)> = merged.into_iter().filter(|(_, w)| *w > 0.0).collect();
    pairs.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.0.cmp(&right.0))
    });
    pairs.truncate(slot_count);

    let sum: f64 = pairs.iter().map(|(_, weight)| *weight).sum();
    let mut indices = Vec::with_capacity(slot_count);
    let mut weights = Vec::with_capacity(slot_count);
    for (index, weight) in pairs {
        indices.push(NifValue::UInt(index as u64));
        weights.push(NifValue::Float(if sum > 0.0 { weight / sum } else { 0.0 }));
    }
    while indices.len() < slot_count {
        indices.push(NifValue::UInt(0));
        weights.push(NifValue::Float(0.0));
    }
    (indices, weights)
}

fn apply_cloth_bone_fold_plan(nif: &mut NifFile, plan: &ClothBoneFoldPlan) {
    if let Some(skin) = nif.blocks.get_mut(plan.skin_id) {
        skin.set_field("Num Bones", NifValue::UInt(plan.kept_bones.len() as u64));
        skin.set_field("Bones", NifValue::Array(plan.kept_bones.clone()));
    }
    let Some(data_id) = plan.data_id else {
        return;
    };
    let Some(kept_bone_list) = plan.kept_bone_list.clone() else {
        return;
    };
    if let Some(data) = nif.blocks.get_mut(data_id) {
        data.set_field("Num Bones", NifValue::UInt(kept_bone_list.len() as u64));
        data.set_field("Bone List", NifValue::Array(kept_bone_list));
    }
}

fn collect_skin_bone_ref_ids(nif: &NifFile) -> HashSet<usize> {
    let mut refs = HashSet::new();
    for block in &nif.blocks {
        if block.type_name != "BSSkin::Instance" {
            continue;
        }
        for value in value_array(block.get_field("Bones")) {
            if let Some(id) =
                value_ref(Some(&value)).and_then(|id| (id >= 0).then_some(id as usize))
            {
                refs.insert(id);
            }
        }
    }
    refs
}

pub fn detach_extra_data_refs(nif: &mut NifFile, remove_ids: &HashSet<usize>) -> usize {
    let mut detached = 0usize;
    for block in nif.blocks.iter_mut() {
        let Some(NifValue::Array(extra_refs)) = block.get_field("Extra Data List").cloned() else {
            continue;
        };
        let mut filtered = Vec::with_capacity(extra_refs.len());
        let before = extra_refs.len();
        for value in extra_refs {
            if value_ref(Some(&value))
                .filter(|id| *id >= 0)
                .is_some_and(|id| remove_ids.contains(&(id as usize)))
            {
                detached += 1;
                continue;
            }
            filtered.push(value);
        }
        if filtered.len() != before {
            block.set_field("Num Extra Data List", NifValue::UInt(filtered.len() as u64));
            block.set_field("Extra Data List", NifValue::Array(filtered));
        }
    }
    detached
}

fn np_collision_physics_block_ids(nif: &NifFile) -> HashSet<usize> {
    nif.blocks
        .iter()
        .filter(|block| block.type_name == "bhkNPCollisionObject")
        .filter_map(|block| field_ref(block, "Data"))
        .filter(|id| *id >= 0)
        .map(|id| id as usize)
        .collect()
}

#[derive(Debug, Clone, Copy, Default)]
struct NifCollisionIntent {
    bsx_flags: u64,
    has_dynamic_bsx: bool,
    has_complex_bsx: bool,
    /// Whether the NIF is an inventory ground-object world model (`GO_*` / `*_GO`). Set dressing and ground objects look
    /// identical to every in-mesh signal, so the role alone separates a lamp that must stay static from a dropped power armor
    /// piece that must fall. Vanilla FO4's own ground objects are dynamic compounds with BSX 194.
    is_ground_object: bool,
    /// `Prn=WEAPON` distinguishes held/dropped weapon models from static set
    /// dressing when both use the same dynamic, non-complex compound layout.
    is_weapon_model: bool,
}

fn nif_collision_intent(nif: &NifFile) -> NifCollisionIntent {
    let bsx_flags = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSXFlags")
        .filter_map(|block| value_u64(block.get_field("Integer Data")))
        .fold(0, |acc, flags| acc | flags);
    NifCollisionIntent {
        bsx_flags,
        has_dynamic_bsx: bsx_flags & BSX_DYNAMIC_FLAG != 0,
        has_complex_bsx: bsx_flags & BSX_COMPLEX_FLAG != 0,
        is_ground_object: is_fo76_ground_object_nif(nif),
        is_weapon_model: is_fo76_weapon_nif(nif),
    }
}

fn source_metadata_for_nif_intent(
    mut metadata: SourceBodyMetadata,
    intent: NifCollisionIntent,
) -> SourceBodyMetadata {
    metadata.is_dynamic = source_body_is_dynamic_for_nif(metadata, intent, None);
    metadata
}

fn source_body_is_dynamic_for_nif(
    metadata: SourceBodyMetadata,
    intent: NifCollisionIntent,
    body: Option<&ExtractedCollisionBody>,
) -> bool {
    // FO76 never drops weapons as physics objects, so its weapon meshes are authored STATIC / KEYFRAMED with no mass and
    // without BSX Dynamic. Vanilla FO4 ships 470 of 471 weapon meshes with collision as dynamic bodies; a static one leaves
    // the dropped weapon frozen in mid-air. Checked before the keyframed guard, since FO4 animated weapon parts are dynamic too.
    if intent.is_weapon_model {
        return true;
    }
    // KEYFRAMED (hknpMotionType==1) bodies are never loose clutter. Keep them out of the refmass fallback below
    // so an animated door with an inertia distribution is not promoted to a dynamic body.
    if metadata.motion_type == Some(1) {
        return false;
    }
    // FO76's ground-object NIFs carry no motionCinfos and mostly declare BSX without Dynamic plus STATIC motion, so the
    // BSX-gated routes below would ship STATIC(1) bodies. Vanilla FO4 ships 189 of 192 `go*.nif` as dynamic clutter, so the
    // role decides; only CLUTTER or STATIC source layers qualify, other layers keep their source behaviour.
    if intent.is_ground_object
        && matches!(metadata.layer, Some(FO4_STATIC_LAYER | FO4_CLUTTER_LAYER))
    {
        return true;
    }
    let is_single_convex = body.is_some_and(source_body_is_single_convex);
    // Set dressing can carry the same motion, BSX and mass distribution as a
    // dropped item. A verified movable MODL owner is considered after extraction.
    if metadata.motion_type == Some(2)
        && intent.has_dynamic_bsx
        && !intent.has_complex_bsx
        && !is_single_convex
        && !intent.is_ground_object
        && !intent.is_weapon_model
    {
        return false;
    }
    if is_dynamic_from_nif_signals(
        metadata.has_ref_mass_distribution,
        metadata.motion_type,
        intent.has_dynamic_bsx,
        intent.has_complex_bsx,
    ) {
        return true;
    }
    metadata.has_ref_mass_distribution && intent.has_dynamic_bsx && is_single_convex
}

fn source_body_is_single_convex(body: &ExtractedCollisionBody) -> bool {
    body.source_primitive.is_some()
        || body.source_polytopes.len() == 1
        || (body.source_polytopes.is_empty()
            && body.meshes.len() == 1
            && body.meshes[0].shape_type == "convex_hull")
}

fn source_is_movable_convex_compound(
    body: &ExtractedCollisionBody,
    metadata: SourceBodyMetadata,
    distribution: Option<havok_native::collision::SourceMassDistribution>,
) -> bool {
    let Some(distribution) = distribution else {
        return false;
    };
    let unit_rotation = |rotation: [f32; 4]| {
        (rotation.iter().map(|v| v * v).sum::<f32>() - 1.0).abs() < 0.01
    };
    metadata.motion_type == Some(2)
        && metadata.layer == Some(FO4_CLUTTER_LAYER)
        && metadata.body_flags.is_some_and(|flags| flags & 0x80 != 0)
        && metadata.material_trigger_type.unwrap_or(0) == 0
        && metadata.body_mass.is_some_and(|mass| mass.is_finite() && mass > 1e-9)
        && metadata.position.is_some_and(|position| position.iter().all(|v| v.is_finite()))
        && metadata.orientation.is_some_and(unit_rotation)
        && distribution.volume.is_finite()
        && distribution.volume > 0.0
        && distribution.unit_inertia.iter().all(|v| v.is_finite() && *v > 0.0)
        && distribution.center_of_mass.iter().all(|v| v.is_finite())
        && unit_rotation(distribution.major_axis_space)
        && body.meshes.len() > 1
        && body.source_compound_children.len() == body.meshes.len()
        && body.source_compound_children.iter().all(|child| {
            let CompoundChildKind::SourcePolytope { shape } = &child.kind else {
                return false;
            };
            child.transform.iter().flatten().all(|v| v.is_finite())
                && shape.validate().is_ok()
                && shape.mass_properties.and_then(|props| props.at_unit_density()).is_some()
        })
}

struct CollisionPlanEntry {
    static_variant: bool,
    source_collision_id: usize,
    /// The source `bhkPhysicsSystem` block (the collision object's Data ref) this body came from.
    /// Non-constrained rebuilds emit one output system per distinct value, mirroring the source partitioning.
    source_system_id: usize,
    source_parent_id: usize,
    source_parent_name: String,
    parent_id: usize,
    parent_name: String,
    planned: PlannedCollisionBody,
    source: Option<SourceCollisionSummary>,
    source_metadata: SourceBodyMetadata,
    nif_collision_intent: NifCollisionIntent,
    in_multi_body_assembly: bool,
    body_mass: Option<f32>,
    /// The source body's true mass distribution (FO76 `hknpRefMassDistribution`), decoded from the source blob. Applied to
    /// dynamic (clutter) bodies; ignored for statics by the builder's `mass > 0` guard.
    mass_distribution: Option<havok_native::collision::SourceMassDistribution>,
}

#[derive(Debug, Clone)]
struct SourceCollisionSummary {
    shape_kind: String,
    shape_summary: String,
    layer: Option<u8>,
    material_crc: Option<u32>,
}

#[derive(Debug, Default)]
struct CollisionChangeSummary {
    shape_changes: usize,
    layer_changes: usize,
    motion_info_changes: usize,
    details: Vec<String>,
}

/// FO76 shows a dropped weapon as a loot bag, so some weapon world models have no collision and fall through the floor in
/// FO4.
pub(crate) fn synthesize_fo76_loose_item_collision(
    nif: &mut NifFile,
    report: &mut ConvertFileReport,
    movable_world_model: Option<bool>,
    static_variant: bool,
) {
    let is_weapon_model = !static_variant && movable_world_model == Some(true) && is_under_weapons_dir(nif);
    if has_live_collision_object(nif) || !(is_weapon_model || is_fo76_ground_object_nif(nif)) {
        return;
    }
    let root_id = nif
        .header
        .footer_roots
        .first()
        .copied()
        .filter(|id| *id >= 0)
        .map(|id| id as usize)
        .filter(|id| *id < nif.blocks.len())
        .unwrap_or(0);
    let metadata = SourceBodyMetadata {
        layer: Some(if static_variant { FO4_STATIC_LAYER } else { FO4_CLUTTER_LAYER }),
        motion_type: Some(if static_variant { 0 } else { 2 }),
        is_dynamic: !static_variant,
        ..SourceBodyMetadata::default()
    };
    let Some((parent_id, mut planned)) =
        plan_visible_aabb_collision_fallback(nif, root_id, 0, metadata, false)
    else {
        report.warnings.push(
            "FO76 loose item collision: no bounded visible geometry was available".to_string(),
        );
        return;
    };
    if is_weapon_model && let Some(shape) = weapon_hull_shape(nif) {
        planned.shape = shape;
        planned.route = CollisionRoute::ClutterConvex;
    }
    let parent_name = nif
        .get_block(parent_id)
        .and_then(|block| string_field(block, "Name"))
        .unwrap_or_default();
    let entry = CollisionPlanEntry {
        static_variant,
        source_collision_id: root_id,
        source_system_id: root_id,
        source_parent_id: root_id,
        source_parent_name: parent_name.clone(),
        parent_id,
        parent_name,
        planned,
        source: None,
        source_metadata: metadata,
        nif_collision_intent: NifCollisionIntent {
            bsx_flags: BSX_HAVOK_FLAG | BSX_DYNAMIC_FLAG | BSX_ARTICULATED_FLAG,
            has_dynamic_bsx: true,
            has_complex_bsx: false,
            is_ground_object: !is_weapon_model,
            is_weapon_model,
        },
        in_multi_body_assembly: false,
        body_mass: is_weapon_model.then_some(FO76_WEAPON_MASS),
        mass_distribution: None,
    };
    match install_fo4_np_collision_system_separate(nif, &[entry]) {
        Ok((count, failures)) if count > 0 => {
            ensure_root_bsx_flags(
                nif,
                parent_id,
                BSX_HAVOK_FLAG | BSX_DYNAMIC_FLAG | BSX_ARTICULATED_FLAG,
            );
            let motion = if static_variant { "static" } else if is_weapon_model { "dynamic weapon" } else { "dynamic clutter" };
            report.changes.push(format!(
                "FO76 loose item collision: synthesized {count} {motion} FO4 collision object(s)"
            ));
            for failure in failures {
                report.warnings.push(format!(
                    "FO76 loose item collision: additional collision build failed ({failure})"
                ));
            }
        }
        Ok((_, failures)) => report.warnings.push(format!(
            "FO76 loose item collision: collision synthesis produced no bodies ({})",
            failures.join("; ")
        )),
        Err(error) => report.warnings.push(format!(
            "FO76 loose item collision: collision synthesis failed ({error})"
        )),
    }
}

const WEAPON_HULL_SLICES: usize = 6;
const WEAPON_HULL_POINTS: usize = 32;
const WEAPON_HULL_MIN_EXTENT: f32 = 0.02;

/// A moving FO4 body must be convex, so the gun becomes a row of hulls: its
/// visible mesh cut into equal slices along the longest axis.
fn weapon_hull_shape(nif: &NifFile) -> Option<MultiBodyShape> {
    let triangles = visible_weapon_triangles(nif);
    let bounds = triangles.iter().flatten().map(|v| v.map(f64::from)).fold(None, grow_aabb);
    let [min, max] = bounds?.map(|corner| corner.map(|value| value as f32));
    let axis = (0..3).max_by(|a, b| (max[*a] - min[*a]).total_cmp(&(max[*b] - min[*b])))?;
    let cut = |slice: usize| min[axis] + (max[axis] - min[axis]) * slice as f32 / WEAPON_HULL_SLICES as f32;
    let mut hulls = (0..WEAPON_HULL_SLICES)
        .filter_map(|slice| {
            let points = triangles
                .iter()
                .flat_map(|triangle| {
                    let above = clip_polygon(triangle, |v| v[axis] - cut(slice));
                    clip_polygon(&above, |v| cut(slice + 1) - v[axis])
                })
                .collect::<Vec<_>>();
            let fitted = crate::operations::collision::simplify_convex_fit_vertices(&points, WEAPON_HULL_POINTS);
            (!fitted.is_empty()).then(|| crate::fo76_collision::padded_convex_vertices(fitted, WEAPON_HULL_MIN_EXTENT))
        })
        .collect::<Vec<_>>();
    if hulls.len() == 1 {
        return hulls.pop().map(|vertices| MultiBodyShape::Polytope { vertices });
    }
    let children = hulls
        .into_iter()
        .map(|vertices| havok_native::collision::CompoundChild {
            transform: havok_native::collision::CompoundChild::identity_transform(),
            kind: CompoundChildKind::Polytope { vertices },
        })
        .collect::<Vec<_>>();
    (!children.is_empty()).then_some(MultiBodyShape::Compound { children })
}

/// Solid (not effect-shaded) triangles in Havok units.
fn visible_weapon_triangles(nif: &NifFile) -> Vec<[[f32; 3]; 3]> {
    use crate::operations::access::{triangle_indices, vertex_positions};
    let parents = nif.parent_map();
    let mut out = Vec::new();
    for block in nif.blocks.iter().filter(|block| matches!(block.type_name.as_str(), "BSTriShape" | "BSSubIndexTriShape")) {
        let is_effect = field_ref(block, "Shader Property")
            .and_then(|id| nif.get_block(usize::try_from(id).ok()?))
            .is_some_and(|shader| shader.type_name == "BSEffectShaderProperty");
        if is_effect {
            continue;
        }
        let mut geometry = block.clone();
        geometry.inflate_geometry();
        let (Some(vertices), Some(triangles)) = (vertex_positions(&geometry), triangle_indices(&geometry)) else {
            continue;
        };
        let world = nif.world_transform_in(&parents, block.block_id);
        let vertices: Vec<[f32; 3]> = vertices
            .into_iter()
            .map(|v| world.apply(v.map(f64::from)).map(|value| value as f32 / HAVOK_SCALE))
            .collect();
        out.extend(triangles.into_iter().filter_map(|[a, b, c]| {
            let corner = |index: i32| vertices.get(usize::try_from(index).ok()?).copied();
            Some([corner(a)?, corner(b)?, corner(c)?])
        }));
    }
    out
}

fn clip_polygon(polygon: &[[f32; 3]], distance: impl Fn(&[f32; 3]) -> f32) -> Vec<[f32; 3]> {
    let mut out = Vec::new();
    for (index, a) in polygon.iter().enumerate() {
        let b = &polygon[(index + 1) % polygon.len()];
        let (da, db) = (distance(a), distance(b));
        if da >= 0.0 {
            out.push(*a);
        }
        if (da < 0.0) != (db < 0.0) {
            let t = da / (da - db);
            out.push(std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t));
        }
    }
    out
}

fn is_fo76_ground_object_nif(nif: &NifFile) -> bool {
    let is_ground_object_name = |name: &str| {
        let name = name.trim_end_matches('\0').to_ascii_lowercase();
        name.ends_with("_go") || name.starts_with("go_")
    };
    if nif
        .path
        .as_deref()
        .and_then(Path::file_stem)
        .and_then(|stem| stem.to_str())
        .is_some_and(is_ground_object_name)
    {
        return true;
    }
    nif.header
        .footer_roots
        .iter()
        .copied()
        .filter(|id| *id >= 0)
        .filter_map(|id| nif.get_block(id as usize))
        .filter_map(|block| string_field(block, "Name"))
        .any(|name| is_ground_object_name(&name))
}

fn is_under_weapons_dir(nif: &NifFile) -> bool {
    nif.path.as_deref().is_some_and(|path| {
        let components = path
            .components()
            .filter_map(|component| component.as_os_str().to_str())
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>();
        let is_pair = |pair: &[String], parent: &str| pair[0] == parent && pair[1] == "weapons";
        components.windows(2).any(|pair| is_pair(pair, "meshes"))
            || components.windows(3).any(|dirs| {
                dirs[0] == "meshes" && (is_pair(&dirs[1..], "atx") || is_pair(&dirs[1..], "bluemoon"))
            })
    })
}

fn is_fo76_weapon_nif(nif: &NifFile) -> bool {
    // Only the WEAP world model carries `Prn=WEAPON`; OMOD part meshes are identified by their `meshes/weapons/` location,
    // and a static receiver freezes the whole assembled gun.
    is_under_weapons_dir(nif)
        || nif
            .blocks
            .iter()
            .filter(|block| block.type_name == "NiStringExtraData")
            .any(|block| {
                string_field(block, "Name")
                    .is_some_and(|name| name.trim_end_matches('\0').eq_ignore_ascii_case("Prn"))
                    && string_field(block, "String Data").is_some_and(|value| {
                        value.trim_end_matches('\0').eq_ignore_ascii_case("WEAPON")
                    })
            })
}

fn rebuild_fo76_np_collision(
    nif: &mut NifFile,
    report: &mut ConvertFileReport,
    movable_world_model: Option<bool>,
    static_variant: bool,
) {
    let mut collision_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "bhkNPCollisionObject")
        .filter(|block| collision_data_is_physics_system(nif, block))
        .map(|block| block.block_id)
        .collect();
    if collision_ids.is_empty() {
        return;
    }
    let source_collision_count = collision_ids.len();
    let mut source_blobs = BTreeMap::new();
    for collision_id in collision_ids.iter().copied() {
        let Some(collision) = nif.get_block(collision_id) else {
            continue;
        };
        let system_id = field_ref(collision, "Data")
            .filter(|id| *id >= 0)
            .map(|id| id as usize)
            .unwrap_or(collision_id);
        source_blobs
            .entry(system_id)
            .or_insert_with(|| collision_physics_blob(nif, collision));
    }
    let source_contexts = source_blobs
        .iter()
        .filter_map(|(system_id, blob)| {
            blob.as_deref()
                .ok()
                .map(|blob| (*system_id, SourceCollisionContext::new(blob)))
        })
        .collect::<BTreeMap<_, _>>();
    let directly_converted = direct_convert_eligible_fo76_static_np_collision_systems(
        nif,
        &collision_ids,
        &source_blobs,
        &source_contexts,
        report,
    );
    collision_ids.retain(|collision_id| !directly_converted.contains(collision_id));
    if collision_ids.is_empty() {
        return;
    }
    // Several physics-system collision objects usually means a static assembly (SCOL combined mesh, multi-part static). Loose
    // multi-part clutter can also have several; keep those dynamic when BSX says the NIF itself is dynamic. Vanilla FO4
    // weapons with several collision objects give each its own dynamic body.
    let nif_intent = nif_collision_intent(nif);
    let in_multi_body_assembly =
        source_collision_count > 1 && !nif_intent.has_dynamic_bsx && !nif_intent.is_weapon_model;

    let mut remove = HashSet::new();
    let mut pending: Vec<CollisionPlanEntry> = Vec::new();
    let mut route_counts = RouteCounts::default();
    let mut regenerated = 0usize;
    let mut degenerate = 0usize;
    let mut degenerate_by_system = BTreeMap::new();
    for collision_id in collision_ids.iter().copied() {
        let Some(collision) = nif.get_block(collision_id).cloned() else {
            continue;
        };
        let body_id = collision
            .get_field("Body ID")
            .and_then(value_usize)
            .unwrap_or(0);
        let has_degenerate_shapes = field_ref(&collision, "Data")
            .filter(|id| *id >= 0)
            .map(|system_id| {
                *degenerate_by_system
                    .entry(system_id as usize)
                    .or_insert_with(|| collision_data_has_degenerate_shapes(nif, &collision))
            })
            .unwrap_or(false);
        if has_degenerate_shapes {
            degenerate += 1;
        }
        let Some(parent_ref) = field_ref(&collision, "Target").filter(|id| *id >= 0) else {
            report.warnings.push(format!(
                "FO76 bhkNPCollisionObject route: nif={}; src_block={collision_id}; body={body_id}; route={}; reason=missing parent target; stripping only",
                nif_diagnostic_path(nif),
                collision_route_name(CollisionRoute::StrippedUnrecoverable)
            ));
            route_counts.bump(CollisionRoute::StrippedUnrecoverable);
            collect_collision_subtree(nif, collision_id, &mut remove);
            continue;
        };
        if nif.get_block(parent_ref as usize).is_none() {
            report.warnings.push(format!(
                "FO76 bhkNPCollisionObject route: nif={}; src_block={collision_id}; parent_block={parent_ref}; body={body_id}; route={}; reason=parent block missing; stripping only",
                nif_diagnostic_path(nif),
                collision_route_name(CollisionRoute::StrippedUnrecoverable)
            ));
            route_counts.bump(CollisionRoute::StrippedUnrecoverable);
            collect_collision_subtree(nif, collision_id, &mut remove);
            continue;
        }
        let source_parent_name = nif
            .get_block(parent_ref as usize)
            .and_then(|block| string_field(block, "Name"))
            .unwrap_or_default();
        let source_system_id = field_ref(&collision, "Data")
            .filter(|id| *id >= 0)
            .map(|id| id as usize)
            .unwrap_or(collision_id);
        let source_blob = source_blobs
            .get(&source_system_id)
            .expect("source collision blob entry");
        let source_context = source_contexts.get(&source_system_id);
        let mut source_metadata = source_context
            .map(|context| context.body_metadata(body_id))
            .unwrap_or_default();
        source_metadata = source_metadata_for_nif_intent(source_metadata, nif_intent);
        // Decode this body's mass distribution so the builder uses the real COM, volume and inertia instead of the AABB
        // approximation; `None` for statics or when undecodable.
        let mass_distribution =
            source_context.and_then(|context| context.mass_distribution(body_id));
        let mut planned_parent_ref = parent_ref as usize;
        let mut source_summary = None;
        let mut planned = match source_blob
            .as_ref()
            .map_err(|error| error.clone())
            .and_then(|_| {
                source_context
                    .expect("successful blob has source context")
                    .extract_body(body_id)
            })
            .and_then(|mut body| {
                source_metadata.is_dynamic =
                    source_body_is_dynamic_for_nif(source_metadata, nif_intent, Some(&body));
                if !source_metadata.is_dynamic
                    && movable_world_model != Some(false)
                    && source_collision_count == 1
                    && nif_intent.has_dynamic_bsx
                    && source_metadata.motion_type == Some(2)
                    && body.meshes.len() > 1
                {
                    let supported = source_context.and_then(|ctx| ctx.movable_compound_instance_count())
                        == Some(body.source_compound_children.len())
                        && source_is_movable_convex_compound(&body, source_metadata, mass_distribution);
                    if supported && movable_world_model == Some(true) {
                        source_metadata.is_dynamic = true;
                    } else if supported {
                        report.warnings.push(format!(
                            "FO76 collision block {collision_id}: source has a dynamic convex compound; kept static because its source world-model record ownership is unavailable"
                        ));
                    } else if movable_world_model == Some(true) {
                        report.warnings.push(format!(
                            "FO76 collision block {collision_id}: kept movable model static because its source compound, constraints, or mass properties could not be represented as a loose FO4 convex compound"
                        ));
                    }
                }
                body.is_dynamic = source_metadata.is_dynamic;
                source_summary = Some(SourceCollisionSummary::from_body(&body));
                classify_source_body(body, in_multi_body_assembly)
            }) {
            Ok(planned) => planned,
            Err(source_error) => {
                if let Some((fallback_parent_id, fallback)) = plan_visible_aabb_collision_fallback(
                    nif,
                    parent_ref as usize,
                    body_id,
                    source_metadata,
                    in_multi_body_assembly,
                ) {
                    let fallback_parent_name = nif
                        .get_block(fallback_parent_id)
                        .and_then(|block| string_field(block, "Name"))
                        .unwrap_or_default();
                    report.warnings.push(format!(
                        "FO76 bhkNPCollisionObject block {collision_id}: source collision unavailable ({source_error}); using visible mesh AABB fallback on block {fallback_parent_id} {fallback_parent_name:?}"
                    ));
                    planned_parent_ref = fallback_parent_id;
                    fallback
                } else if let Some((fallback_parent_id, fallback)) =
                    plan_minimal_aabb_collision_fallback(
                        nif,
                        parent_ref as usize,
                        body_id,
                        source_metadata,
                        in_multi_body_assembly,
                    )
                {
                    let fallback_parent_name = nif
                        .get_block(fallback_parent_id)
                        .and_then(|block| string_field(block, "Name"))
                        .unwrap_or_default();
                    report.warnings.push(format!(
                        "FO76 bhkNPCollisionObject block {collision_id}: source collision unavailable ({source_error}); using minimal AABB fallback on block {fallback_parent_id} {fallback_parent_name:?}"
                    ));
                    planned_parent_ref = fallback_parent_id;
                    fallback
                } else {
                    report.warnings.push(format!(
                        "FO76 bhkNPCollisionObject route: nif={}; src_block={collision_id}; parent_block={parent_ref}; parent_name={source_parent_name:?}; body={body_id}; route={}; reason=source collision unavailable ({source_error}); stripping collision",
                        nif_diagnostic_path(nif),
                        collision_route_name(CollisionRoute::StrippedUnrecoverable)
                    ));
                    if let Some(parent_mut) = nif.blocks.get_mut(parent_ref as usize) {
                        parent_mut.set_field("Collision Object", NifValue::Ref(-1));
                    }
                    route_counts.bump(CollisionRoute::StrippedUnrecoverable);
                    collect_collision_subtree(nif, collision_id, &mut remove);
                    continue;
                }
            }
        };
        if static_variant && matches!(planned.layer, FO4_CLUTTER_LAYER | FO4_ANIMSTATIC_LAYER) {
            planned.layer = FO4_STATIC_LAYER;
        }
        route_counts.bump(planned.route);
        let planned_parent_name = nif
            .get_block(planned_parent_ref)
            .and_then(|block| string_field(block, "Name"))
            .unwrap_or_default();
        pending.push(CollisionPlanEntry {
            static_variant,
            source_collision_id: collision_id,
            source_system_id,
            source_parent_id: parent_ref as usize,
            source_parent_name,
            parent_id: planned_parent_ref,
            parent_name: planned_parent_name,
            planned,
            source: source_summary,
            source_metadata,
            nif_collision_intent: nif_intent,
            in_multi_body_assembly,
            body_mass: source_metadata.body_mass,
            mass_distribution,
        });
        collect_collision_subtree(nif, collision_id, &mut remove);
    }

    pending.sort_by_key(|entry| {
        (
            collision_build_sort_rank(&entry.planned.shape),
            entry.planned.source_body_id,
        )
    });

    // Lift ragdoll/articulation constraints out of the shared source physics system and remap their body handles to the
    // rebuilt body order, so an articulated trap keeps its joints. Static assemblies (SCOL) carry no constraintCinfos.
    let grafted_constraints = (!static_variant)
        .then(|| grafted_constraints_for_pending(nif, &pending)).flatten();

    if !pending.is_empty() {
        // Constrained (articulated) systems remap constraint body handles by position across the whole pending set, so they keep
        // the single combined blob. Everything else mirrors the source bhkPhysicsSystem partitioning: FO4 binds a layer-31 stair
        // helper to the step body of its own system, so merging SCOL members into one system leaves the stairs unclimbable.
        let install_result = if grafted_constraints.is_some() {
            install_fo4_np_collision_system(nif, &pending, grafted_constraints.as_ref())
        } else {
            install_fo4_np_collision_systems_grouped(nif, &mut pending)
        };
        match install_result {
            Ok(count) => {
                regenerated = count;
                for entry in &pending {
                    ensure_rebuilt_collision_bsx_flags(nif, entry);
                }
            }
            Err(error) => match install_fo4_np_collision_system_separate(nif, &pending) {
                Ok((count, failures)) => {
                    regenerated = count;
                    report.warnings.push(format!(
                            "FO76 bhkNPCollisionObject combined rebuild failed ({error}); regenerated {count}/{} collision object(s) as separate FO4 physics system(s)",
                            pending.len()
                        ));
                    for failure in failures {
                        report.warnings.push(format!(
                            "FO76 bhkNPCollisionObject separate rebuild skipped: {failure}"
                        ));
                    }
                    for entry in &pending {
                        ensure_rebuilt_collision_bsx_flags(nif, entry);
                    }
                }
                Err(separate_error) => {
                    report.warnings.push(format!(
                            "FO76 bhkNPCollisionObject rebuild failed; stripping old collision only: {error}; separate fallback failed: {separate_error}"
                ));
                    for entry in &pending {
                        if let Some(parent_mut) = nif.blocks.get_mut(entry.parent_id) {
                            parent_mut.set_field("Collision Object", NifValue::Ref(-1));
                        }
                    }
                }
            },
        }
    }

    remove_blocks(nif, remove);

    let change_summary = summarize_collision_changes(&pending);
    report.changes.push(format!(
        "FO76 hknp collision: replaced {} bhkNPCollisionObject chain(s) ({degenerate} degenerate); regenerated {regenerated} FO4 collision object(s); routes: {}; shape_changes={}; layer_changes={}; motion_info_changes={}",
        collision_ids.len(),
        route_counts.report_fragment(),
        change_summary.shape_changes,
        change_summary.layer_changes,
        change_summary.motion_info_changes,
    ));
    if !change_summary.details.is_empty() {
        report.changes.push(format!(
            "FO76 hknp collision detail: {}",
            change_summary.details.join("; ")
        ));
    }
    for detail in summarize_collision_routes(nif, &pending) {
        report.changes.push(detail);
    }
}

fn direct_convert_eligible_fo76_static_np_collision_systems(
    nif: &mut NifFile,
    collision_ids: &[usize],
    source_blobs: &BTreeMap<usize, Result<Vec<u8>, String>>,
    source_contexts: &BTreeMap<usize, SourceCollisionContext<'_>>,
    report: &mut ConvertFileReport,
) -> HashSet<usize> {
    let nif_intent = nif_collision_intent(nif);
    let has_animation_blocks = nif.blocks.iter().any(|block| {
        block.type_name.contains("Controller")
            || block.type_name.contains("Interpolator")
            || block.type_name.contains("Sequence")
    });
    let mut collisions_by_system: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for collision_id in collision_ids {
        let Some(system_id) = nif
            .get_block(*collision_id)
            .and_then(|collision| field_ref(collision, "Data"))
            .filter(|id| *id >= 0)
            .map(|id| id as usize)
        else {
            continue;
        };
        collisions_by_system
            .entry(system_id)
            .or_default()
            .push(*collision_id);
    }

    let mut converted_collision_ids = HashSet::new();
    let mut converted_system_count = 0usize;
    for (system_id, system_collision_ids) in collisions_by_system {
        let mut body_ids = Vec::with_capacity(system_collision_ids.len());
        let mut target_ids = Vec::with_capacity(system_collision_ids.len());
        let bindings_are_complete = system_collision_ids.iter().all(|collision_id| {
            let Some(collision) = nif.get_block(*collision_id) else {
                return false;
            };
            let Some(body_id) = collision.get_field("Body ID").and_then(value_usize) else {
                return false;
            };
            let Some(target_id) = field_ref(collision, "Target")
                .filter(|id| *id >= 0)
                .map(|id| id as usize)
            else {
                return false;
            };
            body_ids.push(body_id);
            target_ids.push(target_id);
            true
        });
        if !bindings_are_complete {
            continue;
        }

        let Some(source_blob) = source_blobs
            .get(&system_id)
            .and_then(|blob| blob.as_ref().ok())
        else {
            continue;
        };
        let Some(source_context) = source_contexts.get(&system_id) else {
            continue;
        };
        let source_body_count = source_context.body_count();
        let requires_rebuild = nif_intent.has_dynamic_bsx
            || body_ids.iter().copied().any(|body_id| {
                let metadata = source_metadata_for_nif_intent(
                    source_context.body_metadata(body_id),
                    nif_intent,
                );
                metadata.is_dynamic
                    || !metadata.layer.is_some_and(is_direct_static_collision_layer)
                    || (metadata
                        .motion_type
                        .is_some_and(|motion_type| motion_type != 0)
                        && (metadata.has_ref_mass_distribution || has_animation_blocks))
            })
            || target_ids.iter().copied().any(|target_id| {
                nif.get_block(target_id)
                    .and_then(|target| string_field(target, "Name"))
                    .is_some_and(|name| name.to_ascii_lowercase().contains("navcut"))
            });
        if requires_rebuild {
            continue;
        }
        body_ids.sort_unstable();
        if source_body_count == 0
            || source_body_count != body_ids.len()
            || !body_ids.iter().copied().eq(0..source_body_count)
        {
            continue;
        }

        let Ok(converted_blob) = convert_fo76_embedded_static_collision_direct(source_blob) else {
            continue;
        };
        let Some(system) = nif.blocks.get_mut(system_id) else {
            continue;
        };
        system.set_field(
            "Binary Data",
            crate::cloth::bytes_to_byte_array(&converted_blob),
        );
        converted_system_count += 1;
        converted_collision_ids.extend(system_collision_ids);
        for target_id in target_ids {
            ensure_root_havok_bsx_flag(nif, target_id);
        }
    }

    if converted_system_count > 0 {
        report.changes.push(format!(
            "FO76 hknp collision: direct-transcoded {converted_system_count} static physics system(s) in place; preserved {} bhkNPCollisionObject binding(s)",
            converted_collision_ids.len()
        ));
    }
    converted_collision_ids
}

fn is_direct_static_collision_layer(layer: u8) -> bool {
    matches!(
        layer,
        // STATIC, ANIM_STATIC, TRANSPARENT, TREES, PROPS, TERRAIN, GROUND, DEBRIS,
        // TRANSPARENT_SMALL, INVISIBLE_WALL, STAIRHELPER, COLLISIONBOX.
        1 | 2 | 3 | 9 | 10 | 13 | 17 | 19 | 20 | 26 | 27 | 31 | 35
    )
}

/// Remaps `constraintCinfos` body handles (source body indices) onto the rebuilt body order (position in `pending`). `None`
/// when the source carries no constraints or none survive. The articulated trap case is a single physics system, so the
/// first pending entry's blob is enough.
fn grafted_constraints_for_pending(
    nif: &NifFile,
    pending: &[CollisionPlanEntry],
) -> Option<GraftedConstraints> {
    let first = pending.first()?;
    let collision = nif.get_block(first.source_collision_id)?.clone();
    let blob = collision_physics_blob(nif, &collision).ok()?;
    let grafted = havok_native::collision::extract_grafted_constraints(&blob).ok()??;

    let src_to_out: HashMap<u32, u32> = pending
        .iter()
        .enumerate()
        .map(|(out, entry)| (entry.planned.source_body_id as u32, out as u32))
        .collect();

    let cinfos: Vec<GraftCinfo> = grafted
        .cinfos
        .iter()
        .filter_map(|cinfo| {
            Some(GraftCinfo {
                body_a: *src_to_out.get(&cinfo.body_a)?,
                body_b: *src_to_out.get(&cinfo.body_b)?,
                data_object: cinfo.data_object,
                flags: cinfo.flags,
            })
        })
        .collect();
    if cinfos.is_empty() {
        return None;
    }
    Some(GraftedConstraints {
        objects: grafted.objects,
        cinfos,
    })
}

/// FO4 ANIMSTATIC collision layer (2): an animated door, shutter or container part. It must be emitted as a keyframed body
/// (motionId -> motionCinfo): Static yields motionId = HK_INVALID, a static collision object, so the NIF's Open/Close
/// NiControllerSequence never plays. Multi-body systems get a motionCinfo anyway; single-body doors depend on this.
const FO4_ANIMSTATIC_LAYER: u8 = 2;
const FO4_WEAPON_LAYER: u8 = 5;
const FO76_WEAPON_MASS: f32 = 5.0;

fn body_motion_type_for_layer(layer: u8) -> BodyMotionType {
    if layer == FO4_ANIMSTATIC_LAYER {
        BodyMotionType::Keyframed
    } else {
        BodyMotionType::Static
    }
}

fn body_motion_type_for_source(metadata: SourceBodyMetadata, output_layer: u8) -> BodyMotionType {
    if metadata.motion_type == Some(1) {
        BodyMotionType::Keyframed
    } else {
        body_motion_type_for_layer(output_layer)
    }
}

fn body_motion_type_for_entry(entry: &CollisionPlanEntry) -> BodyMotionType {
    if entry.static_variant {
        BodyMotionType::Fixed
    } else {
        body_motion_type_for_source(entry.source_metadata, entry.planned.layer)
    }
}

impl SourceCollisionSummary {
    fn from_body(body: &ExtractedCollisionBody) -> Self {
        Self {
            shape_kind: source_collision_shape_kind(body),
            shape_summary: source_collision_shape_summary(body),
            layer: body.layer,
            material_crc: body.material_crc,
        }
    }
}

fn source_collision_shape_kind(body: &ExtractedCollisionBody) -> String {
    if let Some((primitive, _)) = &body.source_primitive {
        return match primitive {
            havok_native::collision::SourcePrimitiveShape::Sphere { .. } => "sphere",
            havok_native::collision::SourcePrimitiveShape::Capsule(_) => "capsule",
            havok_native::collision::SourcePrimitiveShape::Convex(_) => "convex",
            havok_native::collision::SourcePrimitiveShape::Triangle(_) => "triangle",
        }
        .to_string();
    }
    if body.source_polytopes.len() == 1 {
        return "polytope".to_string();
    }
    if body.meshes.len() != 1 {
        return "compound".to_string();
    }
    match body.meshes[0].shape_type.as_str() {
        "convex_hull" => "polytope".to_string(),
        other => other.to_string(),
    }
}

fn source_collision_shape_summary(body: &ExtractedCollisionBody) -> String {
    if let Some((primitive, _)) = &body.source_primitive {
        return match primitive {
            havok_native::collision::SourcePrimitiveShape::Sphere { radius, .. } => {
                format!("sphere(r={radius:.3})")
            }
            havok_native::collision::SourcePrimitiveShape::Capsule(shape) => format!(
                "capsule({}v/{}p/{}f/{}i,r={:.3},cr={:.3})",
                shape.hull.vertices.len(),
                shape.hull.planes.len(),
                shape.hull.faces.len(),
                shape.hull.indices.len(),
                shape.a[3],
                shape.convex_radius
            ),
            havok_native::collision::SourcePrimitiveShape::Convex(shape) => {
                format!(
                    "convex({}v,cr={:.3})",
                    shape.vertices.len(),
                    shape.convex_radius
                )
            }
            havok_native::collision::SourcePrimitiveShape::Triangle(shape) => {
                format!("triangle({}v,cr={:.3})", shape.vertices.len(), shape.convex_radius)
            }
        };
    }
    if body.source_polytopes.len() == 1 {
        let shape = &body.source_polytopes[0];
        return format!(
            "polytope({}v/{}p/{}f/{}i source)",
            shape.vertices.len(),
            shape.planes.len(),
            shape.faces.len(),
            shape.indices.len()
        );
    }
    if body.meshes.len() == 1 {
        let mesh = &body.meshes[0];
        return format!(
            "{}({}v/{}t)",
            mesh.shape_type,
            mesh.vertices.len(),
            mesh.triangles.len()
        );
    }

    let mut counts = BTreeMap::<&str, usize>::new();
    for mesh in &body.meshes {
        *counts.entry(mesh.shape_type.as_str()).or_default() += 1;
    }
    let kinds = counts
        .iter()
        .map(|(kind, count)| format!("{kind}x{count}"))
        .collect::<Vec<_>>()
        .join(",");
    format!("compound({} children:{kinds})", body.meshes.len())
}

fn output_collision_shape_kind(shape: &MultiBodyShape) -> &'static str {
    match shape {
        MultiBodyShape::Triangle { .. } => "triangle",
        MultiBodyShape::Polytope { .. } | MultiBodyShape::SourcePolytope { .. } => "polytope",
        MultiBodyShape::CompressedMesh { .. } => "compressed_mesh",
        MultiBodyShape::RawCompressedMesh { .. } => "raw_compressed_mesh",
        MultiBodyShape::Compound { .. } | MultiBodyShape::MixedCompound { .. } => "compound",
        MultiBodyShape::Sphere { .. } => "sphere",
        MultiBodyShape::Capsule { .. } => "capsule",
        MultiBodyShape::SourceConvex { .. } => "convex",
    }
}

fn output_collision_shape_summary(shape: &MultiBodyShape) -> String {
    match shape {
        MultiBodyShape::Triangle { shape } => format!("triangle({}v,cr={:.3})", shape.vertices.len(), shape.convex_radius),
        MultiBodyShape::Polytope { vertices } => format!("polytope({}v)", vertices.len()),
        MultiBodyShape::SourcePolytope { shape } => format!(
            "polytope({}v/{}p/{}f/{}i source)",
            shape.vertices.len(),
            shape.planes.len(),
            shape.faces.len(),
            shape.indices.len()
        ),
        MultiBodyShape::CompressedMesh {
            vertices,
            triangles,
        } => format!("compressed_mesh({}v/{}t)", vertices.len(), triangles.len()),
        MultiBodyShape::RawCompressedMesh { .. } => "raw_compressed_mesh".to_string(),
        MultiBodyShape::Compound { children } => {
            format!(
                "compound({} children:{})",
                children.len(),
                output_compound_child_counts(children)
            )
        }
        MultiBodyShape::MixedCompound { children } => format!("compound({} mixed children)", children.len()),
        MultiBodyShape::Sphere { radius, .. } => format!("sphere(r={radius:.3})"),
        MultiBodyShape::Capsule { shape } => {
            format!(
                "capsule({}v,r={:.3},cr={:.3})",
                shape.hull.vertices.len(),
                shape.a[3],
                shape.convex_radius
            )
        }
        MultiBodyShape::SourceConvex { shape } => {
            format!(
                "convex({}v,cr={:.3})",
                shape.vertices.len(),
                shape.convex_radius
            )
        }
    }
}

fn output_compound_child_counts(children: &[havok_native::collision::CompoundChild]) -> String {
    let mut counts = BTreeMap::<&str, usize>::new();
    for child in children {
        *counts
            .entry(output_compound_child_kind(&child.kind))
            .or_default() += 1;
    }
    counts
        .iter()
        .map(|(kind, count)| format!("{kind}x{count}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn output_compound_child_kind(kind: &CompoundChildKind) -> &'static str {
    match kind {
        CompoundChildKind::Polytope { .. } => "polytope",
        CompoundChildKind::SourcePolytope { .. } => "source_polytope",
        CompoundChildKind::CompressedMesh { .. } => "compressed_mesh",
    }
}

fn output_motion_policy(entries: &[CollisionPlanEntry], index: usize) -> String {
    let has_keyframed = entries
        .iter()
        .any(|entry| body_motion_type_for_entry(entry) == BodyMotionType::Keyframed);
    let cm_count = entries
        .iter()
        .filter(|entry| {
            matches!(
                entry.planned.shape,
                MultiBodyShape::CompressedMesh { .. } | MultiBodyShape::RawCompressedMesh { .. }
            )
        })
        .count();
    let all_bodies_compressed = cm_count == entries.len();
    let entry = &entries[index];
    let motion_type = body_motion_type_for_entry(entry);
    let needs_motion_cinfo = if motion_type == BodyMotionType::Fixed {
        false
    } else if motion_type == BodyMotionType::Keyframed {
        true
    } else if entry.planned.layer == FO4_CLUTTER_LAYER {
        true
    } else {
        match (&entry.planned.shape, motion_type) {
            _ if has_keyframed => false,
            (
                MultiBodyShape::CompressedMesh { .. } | MultiBodyShape::RawCompressedMesh { .. },
                _,
            ) if entries.len() > 1 && all_bodies_compressed => true,
            _ => false,
        }
    };
    let motion_label = if motion_type == BodyMotionType::Keyframed {
        "keyframed"
    } else if entry.planned.layer == FO4_CLUTTER_LAYER {
        "dynamic-clutter"
    } else {
        "static"
    };
    let cinfo_label = if needs_motion_cinfo {
        "motionCinfo"
    } else {
        "no-motionCinfo"
    };
    let mass_label =
        if entry.planned.layer == FO4_CLUTTER_LAYER && motion_type != BodyMotionType::Keyframed {
            "+clutter-mass"
        } else {
            ""
        };
    format!("{motion_label}+{cinfo_label}{mass_label}")
}

fn summarize_collision_changes(entries: &[CollisionPlanEntry]) -> CollisionChangeSummary {
    let mut summary = CollisionChangeSummary::default();
    let mut changed_entries = 0usize;
    for (idx, entry) in entries.iter().enumerate() {
        let Some(source) = &entry.source else {
            continue;
        };
        let output_shape_kind = output_collision_shape_kind(&entry.planned.shape);
        let source_motion = source_motion_policy_from_metadata(entry.source_metadata);
        let output_motion = output_motion_policy(entries, idx);
        let shape_changed = source.shape_kind != output_shape_kind;
        let layer_changed = source.layer != Some(entry.planned.layer);
        let motion_changed = source_motion != output_motion;
        if shape_changed {
            summary.shape_changes += 1;
        }
        if layer_changed {
            summary.layer_changes += 1;
        }
        if motion_changed {
            summary.motion_info_changes += 1;
        }
        if shape_changed || layer_changed || motion_changed {
            changed_entries += 1;
            if summary.details.len() < 8 {
                summary.details.push(format!(
                    "{}: body={} shape {} -> {}; layer {} -> {}; motion {} -> {}; route={}",
                    collision_parent_label(entry),
                    entry.planned.source_body_id,
                    source.shape_summary,
                    output_collision_shape_summary(&entry.planned.shape),
                    source
                        .layer
                        .map(|layer| layer.to_string())
                        .unwrap_or_else(|| "unknown".to_string()),
                    entry.planned.layer,
                    source_motion,
                    output_motion,
                    collision_route_name(entry.planned.route)
                ));
            }
        }
    }
    if changed_entries > summary.details.len() {
        let omitted = changed_entries - summary.details.len();
        summary
            .details
            .push(format!("+{omitted} more change marker(s)"));
    }
    summary
}

fn summarize_collision_routes(nif: &NifFile, entries: &[CollisionPlanEntry]) -> Vec<String> {
    entries
        .iter()
        .enumerate()
        .map(|(idx, _)| {
            format!(
                "FO76 hknp collision route: nif={}; {}",
                nif_diagnostic_path(nif),
                collision_route_detail(entries, idx)
            )
        })
        .collect()
}

fn collision_route_detail(entries: &[CollisionPlanEntry], index: usize) -> String {
    let entry = &entries[index];
    let source = entry
        .source
        .as_ref()
        .map(|source| source.shape_summary.as_str())
        .unwrap_or("unavailable");
    let source_layer = entry
        .source
        .as_ref()
        .and_then(|source| source.layer)
        .or(entry.source_metadata.layer);
    let source_material = entry
        .source
        .as_ref()
        .and_then(|source| source.material_crc)
        .or(entry.source_metadata.material_crc);
    let source_motion = source_motion_policy_from_metadata(entry.source_metadata);
    let mut detail = format!(
        "src_block={}; source_parent={}; body={}; route={}; source_shape={source}; output_shape={}; filter=layer {}->{}; material {}->{}; motion {} -> {}; meta={}",
        entry.source_collision_id,
        source_parent_label(entry),
        entry.planned.source_body_id,
        collision_route_name(entry.planned.route),
        output_collision_shape_summary(&entry.planned.shape),
        format_layer(source_layer),
        entry.planned.layer,
        format_material_crc(source_material),
        format_material_crc(entry.planned.material_crc),
        source_motion,
        output_motion_policy(entries, index),
        source_metadata_fragment(entry),
    );
    if entry.parent_id != entry.source_parent_id {
        detail.push_str(&format!(
            "; output_parent={}",
            collision_parent_label(entry)
        ));
    }
    if let Some(notes) = collision_decision_notes(entry) {
        detail.push_str("; notes=");
        detail.push_str(&notes);
    }
    detail
}

fn source_parent_label(entry: &CollisionPlanEntry) -> String {
    if entry.source_parent_name.is_empty() {
        format!("block={}", entry.source_parent_id)
    } else {
        format!(
            "block={} name={:?}",
            entry.source_parent_id, entry.source_parent_name
        )
    }
}

fn source_motion_policy_from_metadata(metadata: SourceBodyMetadata) -> &'static str {
    if metadata.motion_type == Some(1) {
        if metadata.has_ref_mass_distribution {
            "keyframed-refmass"
        } else {
            "keyframed-motionType"
        }
    } else if metadata.is_dynamic {
        if metadata.has_ref_mass_distribution {
            "dynamic-refmass"
        } else {
            "dynamic-motionType"
        }
    } else if metadata.has_ref_mass_distribution {
        "static/refmass-nonmovable"
    } else if metadata.layer == Some(FO4_ANIMSTATIC_LAYER) {
        "keyframed-layer2"
    } else {
        "static/no-refmass"
    }
}

fn source_metadata_fragment(entry: &CollisionPlanEntry) -> String {
    format!(
        "motion_type:{},flags:{},mass:{},refmass:{},dynamic:{},bsx:0x{:X}(dynamic:{},complex:{}),assembly:{}",
        format_motion_type(entry.source_metadata.motion_type),
        format_body_flags(entry.source_metadata.body_flags),
        format_mass(entry.body_mass),
        yes_no(entry.mass_distribution.is_some()),
        yes_no(entry.source_metadata.is_dynamic),
        entry.nif_collision_intent.bsx_flags,
        yes_no(entry.nif_collision_intent.has_dynamic_bsx),
        yes_no(entry.nif_collision_intent.has_complex_bsx),
        if entry.in_multi_body_assembly {
            "multi-static"
        } else {
            "single"
        },
    )
}

fn collision_decision_notes(entry: &CollisionPlanEntry) -> Option<String> {
    let mut notes = Vec::new();
    if entry.source.is_none() {
        notes.push("source-shape-undecodable");
    }
    if entry.source_metadata.is_dynamic && entry.in_multi_body_assembly {
        notes.push("dynamic-source-in-static-assembly");
    }
    if entry.mass_distribution.is_some()
        && entry.source_metadata.motion_type == Some(1)
        && !entry.source_metadata.is_dynamic
    {
        notes.push("keyframed-refmass-kept-keyframed");
    } else if entry.mass_distribution.is_some() && !entry.source_metadata.is_dynamic {
        notes.push("refmass-without-dynamic-complex-bsx-kept-static");
    }
    if entry.source_metadata.motion_type == Some(2)
        && !entry.source_metadata.is_dynamic
        && !entry.nif_collision_intent.has_dynamic_bsx
    {
        notes.push("dynamic-motion-without-bsx-kept-static");
    }
    if entry.source_metadata.layer == Some(FO4_CLUTTER_LAYER)
        && entry.planned.layer == FO4_STATIC_LAYER
    {
        notes.push("clutter-layer-demoted-to-static");
    }
    if notes.is_empty() {
        None
    } else {
        Some(notes.join(","))
    }
}

fn format_layer(layer: Option<u8>) -> String {
    layer
        .map(|layer| layer.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn format_material_crc(material_crc: Option<u32>) -> String {
    material_crc
        .map(|crc| format!("0x{crc:08X}"))
        .unwrap_or_else(|| "none".to_string())
}

fn format_motion_type(motion_type: Option<u8>) -> String {
    motion_type
        .map(|motion_type| format!("{}({motion_type})", motion_type_label(motion_type as i64)))
        .unwrap_or_else(|| "unknown".to_string())
}

fn format_mass(mass: Option<f32>) -> String {
    mass.map(|mass| format!("{mass:.3}"))
        .unwrap_or_else(|| "none".to_string())
}

fn format_body_flags(flags: Option<i64>) -> String {
    flags
        .map(|flags| format!("0x{flags:X}"))
        .unwrap_or_else(|| "unknown".to_string())
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn collision_parent_label(entry: &CollisionPlanEntry) -> String {
    if entry.parent_name.is_empty() {
        format!("block={}", entry.parent_id)
    } else {
        format!("block={} name={:?}", entry.parent_id, entry.parent_name)
    }
}

fn collision_route_name(route: CollisionRoute) -> &'static str {
    match route {
        CollisionRoute::SourceSphere => "source-sphere",
        CollisionRoute::SourceCapsule => "source-capsule",
        CollisionRoute::SourceConvex => "source-convex",
        CollisionRoute::SourcePolytope => "source-polytope",
        CollisionRoute::SourceCompound => "source-compound",
        CollisionRoute::SourceCompressedMesh => "source-compressed-mesh",
        CollisionRoute::ClutterConvex => "clutter-convex",
        CollisionRoute::VisibleMeshAabbFallback => "visible-mesh-aabb-fallback",
        CollisionRoute::StrippedUnrecoverable => "stripped-unrecoverable",
    }
}

fn build_validated_np_blob(
    bodies: &[MultiBodyShape],
    material_crcs: &[Option<u32>],
    body_metas: &[BodyMeta],
    opts: &BuildOptions,
    constraints: Option<&GraftedConstraints>,
    diagnostic_context: &str,
) -> Result<std::sync::Arc<Vec<u8>>, String> {
    let blob = with_collision_diagnostic_context(diagnostic_context, || {
        build_fo4_multi_body_collision_with_constraints(
            bodies,
            opts,
            Some(material_crcs),
            Some(body_metas),
            constraints,
        )
    })
    .map_err(|error| error.to_string())?;
    let summary = havok_native::api::havok_collision_summary(&blob)
        .map_err(|error| format!("rebuilt FO4 collision summary failed: {error}"))?;
    if collision_summary_is_invalid(&summary) {
        return Err(
            "rebuilt FO4 collision summary is invalid (degenerate / NaN inertia / unresolved dynamic motion)"
                .to_string(),
        );
    }
    Ok(std::sync::Arc::new(blob))
}

fn np_collision_diagnostic_context(nif: &NifFile, entries: &[CollisionPlanEntry]) -> String {
    let mut parents = entries
        .iter()
        .take(8)
        .map(np_collision_parent_diagnostic)
        .collect::<Vec<_>>();
    if entries.len() > parents.len() {
        parents.push(format!("+{} more", entries.len() - parents.len()));
    }
    let parents = if parents.is_empty() {
        "none".to_string()
    } else {
        parents.join(", ")
    };
    format!("nif={}; parents={parents}", nif_diagnostic_path(nif))
}

fn np_collision_entry_diagnostic_context(
    nif: &NifFile,
    parent_id: usize,
    parent_name: &str,
    planned: &PlannedCollisionBody,
) -> String {
    format!(
        "nif={}; parent={}",
        nif_diagnostic_path(nif),
        np_collision_parent_diagnostic_parts(parent_id, parent_name, planned.source_body_id)
    )
}

fn nif_diagnostic_path(nif: &NifFile) -> String {
    nif.path
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "<in-memory NIF>".to_string())
}

fn np_collision_parent_diagnostic(entry: &CollisionPlanEntry) -> String {
    np_collision_parent_diagnostic_parts(
        entry.parent_id,
        &entry.parent_name,
        entry.planned.source_body_id,
    )
}

fn np_collision_parent_diagnostic_parts(
    parent_id: usize,
    parent_name: &str,
    source_body_id: usize,
) -> String {
    if parent_name.is_empty() {
        format!("block={parent_id}; body={source_body_id}")
    } else {
        format!(
            "block={parent_id}; name={parent_name:?}; body={}",
            source_body_id
        )
    }
}

fn np_collision_body_frame(
    metadata: SourceBodyMetadata,
    preserve_source_frame: bool,
) -> ([f32; 4], [f32; 4]) {
    if preserve_source_frame {
        (
            metadata.position.unwrap_or([0.0; 4]),
            metadata.orientation.unwrap_or([0.0, 0.0, 0.0, 1.0]),
        )
    } else {
        ([0.0; 4], [0.0, 0.0, 0.0, 1.0])
    }
}

fn install_fo4_np_collision_system(
    nif: &mut NifFile,
    entries: &[CollisionPlanEntry],
    constraints: Option<&GraftedConstraints>,
) -> Result<usize, String> {
    let is_articulated = constraints.is_some_and(|constraints| !constraints.is_empty());
    let bodies = entries
        .iter()
        .map(|entry| entry.planned.shape.clone())
        .collect::<Vec<_>>();
    let material_crcs = entries
        .iter()
        .map(|entry| entry.planned.material_crc)
        .collect::<Vec<_>>();
    let body_metas = entries
        .iter()
        .map(|entry| {
            // Exact convex instance transforms are local to their source body.
            let loose_compound = entries.len() == 1 && entry.source_metadata.is_dynamic
                && entry.planned.route == CollisionRoute::SourceCompound;
            let debris = is_dynamic_debris_entry(entry);
            let (position, orientation) = np_collision_body_frame(
                entry.source_metadata, is_articulated || loose_compound || debris,
            );
            BodyMeta {
                // In a constrained assembly the source group/system filter bits keep the linked bodies from self-colliding,
                // so the full filter is carried; otherwise the builder writes just the layer.
                collision_filter_info: constraints.and(entry.source_metadata.collision_filter_info),
                filter_verbatim: false,
                body_flags_verbatim: false,
                layer: fo4_body_layer(entry),
                body_flags: entry.source_metadata.body_flags,
                material_flags: entry.source_metadata.material_flags,
                material_trigger_type: entry.source_metadata.material_trigger_type,
                contact_material: entry.source_metadata.contact_material,
                source_motion: entry.source_metadata.source_motion.map(|motion| motion.in_system(entry.source_system_id)),
                // Static multi-body set dressing has world-baked shapes and must stay at origin. Articulated systems differ: their
                // constraint pivots are relative to each source body frame, so dropping those frames spawns every segment at one point.
                position,
                orientation,
                motion_type: body_motion_type_for_entry(entry),
                body_mass: entry.body_mass,
                mass_distribution: entry.mass_distribution,
                dynamic: (is_dynamic_weapon_entry(entry) || debris).then_some(true),
            }
        })
        .collect::<Vec<_>>();
    let opts = BuildOptions {
        friction: 0.5,
        restitution: 0.4,
        layer: 1,
        mass: 0.0,
        convex_radius: DEFAULT_COLLISION_RADIUS as f32,
        materials: Vec::new(),
        user_data: None,
        body_props_raw: None,
        mass_distribution: None,
    };
    let diagnostic_context = np_collision_diagnostic_context(nif, entries);
    let blob = build_validated_np_blob(
        &bodies,
        &material_crcs,
        &body_metas,
        &opts,
        constraints,
        &diagnostic_context,
    )?;

    let mut collision_ids = Vec::with_capacity(entries.len());
    for (body_id, entry) in entries.iter().enumerate() {
        let mut collision_fields = IndexMap::new();
        collision_fields.insert("Flags".to_string(), NifValue::UInt(0x80));
        collision_fields.insert("Target".to_string(), NifValue::Ref(entry.parent_id as i32));
        collision_fields.insert("Body ID".to_string(), NifValue::UInt(body_id as u64));
        collision_fields.insert("Data".to_string(), NifValue::Ref(-1));
        let collision_id = nif.add_block("bhkNPCollisionObject", Some(collision_fields));
        let parent = nif
            .blocks
            .get_mut(entry.parent_id)
            .ok_or_else(|| format!("collision parent block {} missing", entry.parent_id))?;
        parent.set_field("Collision Object", NifValue::Ref(collision_id as i32));
        collision_ids.push(collision_id);
    }

    let mut physics_fields = IndexMap::new();
    physics_fields.insert(
        "Binary Data".to_string(),
        crate::cloth::bytes_to_byte_array(&blob),
    );
    let physics_id = nif.add_block("bhkPhysicsSystem", Some(physics_fields));

    for collision_id in collision_ids {
        let collision = nif
            .blocks
            .get_mut(collision_id)
            .ok_or_else(|| format!("collision block {collision_id} missing"))?;
        collision.set_field("Data", NifValue::Ref(physics_id as i32));
    }

    Ok(entries.len())
}

/// Emits one FO4 physics system per distinct source `bhkPhysicsSystem`, keeping the source's body grouping (a stair-step
/// body and its layer-31 helper stay paired). Reorders `entries` so each group is a contiguous slice.
fn install_fo4_np_collision_systems_grouped(
    nif: &mut NifFile,
    entries: &mut [CollisionPlanEntry],
) -> Result<usize, String> {
    let initial_block_count = nif.blocks.len();
    let original_parent_collisions = entries
        .iter()
        .map(|entry| {
            (
                entry.parent_id,
                nif.get_block(entry.parent_id)
                    .and_then(|parent| parent.get_field("Collision Object"))
                    .cloned(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut group_rank: Vec<usize> = Vec::new();
    for entry in entries.iter() {
        if !group_rank.contains(&entry.source_system_id) {
            group_rank.push(entry.source_system_id);
        }
    }
    entries.sort_by_key(|entry| {
        group_rank
            .iter()
            .position(|id| *id == entry.source_system_id)
            .unwrap_or(usize::MAX)
    });
    let mut regenerated = 0usize;
    let mut start = 0usize;
    while start < entries.len() {
        let key = entries[start].source_system_id;
        let mut end = start;
        while end < entries.len() && entries[end].source_system_id == key {
            end += 1;
        }
        match install_fo4_np_collision_system(nif, &entries[start..end], None) {
            Ok(count) => regenerated += count,
            Err(error) => {
                nif.blocks.truncate(initial_block_count);
                for (parent_id, collision) in original_parent_collisions {
                    let Some(parent) = nif.blocks.get_mut(parent_id) else {
                        continue;
                    };
                    match collision {
                        Some(value) => parent.set_field("Collision Object", value),
                        None => parent.fields.retain(|name, _| name != "Collision Object"),
                    }
                }
                nif.rebuild_header();
                return Err(error);
            }
        }
        start = end;
    }
    Ok(regenerated)
}

fn install_fo4_np_collision_system_separate(
    nif: &mut NifFile,
    entries: &[CollisionPlanEntry],
) -> Result<(usize, Vec<String>), String> {
    let mut built = Vec::new();
    let mut failures = Vec::new();
    for entry in entries {
        let bodies = [entry.planned.shape.clone()];
        let material_crcs = [entry.planned.material_crc];
        let debris = is_dynamic_debris_entry(entry);
        let (position, orientation) = np_collision_body_frame(entry.source_metadata, debris);
        let body_metas = [BodyMeta {
            collision_filter_info: None,
            filter_verbatim: false,
            body_flags_verbatim: false,
            layer: fo4_body_layer(entry),
            body_flags: entry.source_metadata.body_flags,
            material_flags: entry.source_metadata.material_flags,
            material_trigger_type: entry.source_metadata.material_trigger_type,
            contact_material: entry.source_metadata.contact_material,
            source_motion: entry.source_metadata.source_motion,
            position,
            orientation,
            motion_type: body_motion_type_for_entry(entry),
            body_mass: entry.body_mass,
            mass_distribution: entry.mass_distribution,
            dynamic: (is_dynamic_weapon_entry(entry) || debris).then_some(true),
        }];
        let opts = BuildOptions {
            friction: 0.5,
            restitution: 0.4,
            layer: 1,
            mass: 0.0,
            convex_radius: DEFAULT_COLLISION_RADIUS as f32,
            materials: Vec::new(),
            user_data: None,
            body_props_raw: None,
            mass_distribution: None,
        };
        let diagnostic_context = np_collision_entry_diagnostic_context(
            nif,
            entry.parent_id,
            &entry.parent_name,
            &entry.planned,
        );
        // The separate/fallback path emits one single-body blob per entry, so there is no second body for a
        // constraint to link. Constraints ride only on the combined multi-body blob.
        match build_validated_np_blob(
            &bodies,
            &material_crcs,
            &body_metas,
            &opts,
            None,
            &diagnostic_context,
        ) {
            Ok(blob) => built.push((entry.parent_id, blob)),
            Err(error) => failures.push(format!(
                "parent block {} ({}) body {}: {error}",
                entry.parent_id, entry.parent_name, entry.planned.source_body_id
            )),
        }
    }

    if built.is_empty() {
        return Err(if failures.is_empty() {
            "no collision bodies were built".to_string()
        } else {
            failures.join("; ")
        });
    }

    for entry in entries {
        if let Some(parent) = nif.blocks.get_mut(entry.parent_id) {
            parent.set_field("Collision Object", NifValue::Ref(-1));
        }
    }

    for (parent_id, blob) in &built {
        let mut collision_fields = IndexMap::new();
        collision_fields.insert("Flags".to_string(), NifValue::UInt(0x80));
        collision_fields.insert("Target".to_string(), NifValue::Ref(*parent_id as i32));
        collision_fields.insert("Body ID".to_string(), NifValue::UInt(0));
        collision_fields.insert("Data".to_string(), NifValue::Ref(-1));
        let collision_id = nif.add_block("bhkNPCollisionObject", Some(collision_fields));

        let mut physics_fields = IndexMap::new();
        physics_fields.insert(
            "Binary Data".to_string(),
            crate::cloth::bytes_to_byte_array(blob),
        );
        let physics_id = nif.add_block("bhkPhysicsSystem", Some(physics_fields));

        let collision = nif
            .blocks
            .get_mut(collision_id)
            .ok_or_else(|| format!("collision block {collision_id} missing"))?;
        collision.set_field("Data", NifValue::Ref(physics_id as i32));
        let parent = nif
            .blocks
            .get_mut(*parent_id)
            .ok_or_else(|| format!("collision parent block {parent_id} missing"))?;
        parent.set_field("Collision Object", NifValue::Ref(collision_id as i32));
    }

    Ok((built.len(), failures))
}

fn plan_visible_aabb_collision_fallback(
    nif: &NifFile,
    parent_id: usize,
    body_id: usize,
    metadata: SourceBodyMetadata,
    in_multi_body_assembly: bool,
) -> Option<(usize, PlannedCollisionBody)> {
    let (target_parent_id, aabb_vertices) = visible_aabb_fallback_vertices(nif, parent_id)?;
    let resolved_layer =
        resolve_aabb_fallback_layer(metadata.layer, metadata.is_dynamic, in_multi_body_assembly);
    Some((
        target_parent_id,
        PlannedCollisionBody {
            source_body_id: body_id,
            route: CollisionRoute::VisibleMeshAabbFallback,
            layer: resolved_layer,
            material_crc: metadata.material_crc,
            shape: MultiBodyShape::Polytope {
                vertices: nif_vertices_to_havok(&aabb_vertices),
            },
        },
    ))
}

fn plan_minimal_aabb_collision_fallback(
    nif: &NifFile,
    parent_id: usize,
    body_id: usize,
    metadata: SourceBodyMetadata,
    in_multi_body_assembly: bool,
) -> Option<(usize, PlannedCollisionBody)> {
    nif.get_block(parent_id)?;
    let resolved_layer =
        resolve_aabb_fallback_layer(metadata.layer, metadata.is_dynamic, in_multi_body_assembly);
    Some((
        parent_id,
        PlannedCollisionBody {
            source_body_id: body_id,
            route: CollisionRoute::VisibleMeshAabbFallback,
            layer: resolved_layer,
            material_crc: metadata.material_crc,
            shape: MultiBodyShape::Polytope {
                vertices: nif_vertices_to_havok(&minimal_aabb_vertices()),
            },
        },
    ))
}

fn resolve_aabb_fallback_layer(
    source_layer: Option<u8>,
    source_is_dynamic: bool,
    in_multi_body_assembly: bool,
) -> u8 {
    if source_is_dynamic && !in_multi_body_assembly {
        return FO4_CLUTTER_LAYER;
    }
    if source_layer == Some(FO4_CLUTTER_LAYER) {
        return FO4_STATIC_LAYER;
    }
    source_layer.unwrap_or(FO4_STATIC_LAYER)
}

fn visible_aabb_fallback_vertices(
    nif: &NifFile,
    parent_id: usize,
) -> Option<(usize, Vec<[f32; 3]>)> {
    let mut candidates = vec![parent_id, scene_root_id(nif, parent_id), 0];
    candidates.dedup();
    for candidate_id in candidates {
        let vertices = collect_geometry_vertices(nif, candidate_id);
        if vertices.len() < 3 {
            continue;
        }
        if let Some(aabb) = bounded_aabb_vertices(&vertices) {
            return Some((candidate_id, aabb));
        }
    }
    None
}

fn minimal_aabb_vertices() -> Vec<[f32; 3]> {
    let half = FO76_VISIBLE_AABB_FALLBACK_MIN_EXTENT * 0.5;
    vec![
        [-half, -half, -half],
        [half, -half, -half],
        [-half, half, -half],
        [half, half, -half],
        [-half, -half, half],
        [half, -half, half],
        [-half, half, half],
        [half, half, half],
    ]
}

fn bounded_aabb_vertices(vertices: &[[f32; 3]]) -> Option<Vec<[f32; 3]>> {
    let mut mins = vertices.first().copied()?;
    let mut maxs = mins;
    for vertex in vertices.iter().skip(1) {
        for axis in 0..3 {
            mins[axis] = mins[axis].min(vertex[axis]);
            maxs[axis] = maxs[axis].max(vertex[axis]);
        }
    }

    for axis in 0..3 {
        let extent = maxs[axis] - mins[axis];
        if extent > FO76_VISIBLE_AABB_FALLBACK_MAX_EXTENT {
            return None;
        }
        if extent < FO76_VISIBLE_AABB_FALLBACK_MIN_EXTENT {
            let center = (mins[axis] + maxs[axis]) * 0.5;
            let half = FO76_VISIBLE_AABB_FALLBACK_MIN_EXTENT * 0.5;
            mins[axis] = center - half;
            maxs[axis] = center + half;
        }
    }

    Some(vec![
        [mins[0], mins[1], mins[2]],
        [maxs[0], mins[1], mins[2]],
        [mins[0], maxs[1], mins[2]],
        [maxs[0], maxs[1], mins[2]],
        [mins[0], mins[1], maxs[2]],
        [maxs[0], mins[1], maxs[2]],
        [mins[0], maxs[1], maxs[2]],
        [maxs[0], maxs[1], maxs[2]],
    ])
}

fn collision_build_sort_rank(shape: &MultiBodyShape) -> usize {
    match shape {
        MultiBodyShape::CompressedMesh { .. } | MultiBodyShape::RawCompressedMesh { .. } => 0,
        _ => 1,
    }
}

fn collision_data_is_physics_system(nif: &NifFile, collision: &NifBlock) -> bool {
    let Some(data_ref) = field_ref(collision, "Data").filter(|id| *id >= 0) else {
        return false;
    };
    let Some(data_block) = nif.get_block(data_ref as usize) else {
        return false;
    };
    data_block.type_name == "bhkPhysicsSystem"
}

fn collision_physics_blob(nif: &NifFile, collision: &NifBlock) -> Result<Vec<u8>, String> {
    let data_ref = field_ref(collision, "Data")
        .filter(|id| *id >= 0)
        .ok_or_else(|| "collision Data ref is missing".to_string())?;
    let data_block = nif
        .get_block(data_ref as usize)
        .ok_or_else(|| format!("collision Data block {data_ref} is missing"))?;
    let binary_data = data_block
        .get_field("Binary Data")
        .ok_or_else(|| format!("bhkPhysicsSystem block {data_ref} has no Binary Data"))?;
    crate::cloth::byte_array_to_bytes(binary_data).map_err(|error| error.to_string())
}

fn collision_data_has_degenerate_shapes(nif: &NifFile, collision: &NifBlock) -> bool {
    let Some(data_ref) = field_ref(collision, "Data").filter(|id| *id >= 0) else {
        return false;
    };
    let Some(data_block) = nif.get_block(data_ref as usize) else {
        return false;
    };
    let Some(binary_data) = data_block.get_field("Binary Data").cloned() else {
        return false;
    };
    let Ok(bytes) = crate::cloth::byte_array_to_bytes(&binary_data) else {
        return true;
    };
    if bytes.is_empty() {
        return false;
    }
    fo4_havok_blob_needs_collision_rebuild(&bytes)
}

fn fo4_havok_blob_needs_collision_rebuild(bytes: &[u8]) -> bool {
    match havok_native::api::havok_collision_summary(bytes) {
        Ok(summary) => summary_has_degenerate_collision_shape(&summary),
        Err(_) => true,
    }
}

#[derive(Debug, Clone)]
struct LegacyDynamicCollision {
    shape: Option<MultiBodyShape>,
    position: [f32; 4],
    orientation: [f32; 4],
    mass: f32,
    friction: f32,
    restitution: f32,
}

fn regenerate_fo4_collision(nif: &mut NifFile, source_game: &str, report: &mut ConvertFileReport) {
    retarget_ownerless_collision_objects(nif);
    if matches!(source_game, "fnv" | "fo3") {
        // Gore chunks and hanging props are constrained assemblies; built per body they could only stay static. A dynamic-BSX
        // NIF's loose moving bodies join the assembly's system (dismemberment needs one); without the flag the per-body path
        // below keeps them static.
        let one_system = nif_collision_intent(nif).has_dynamic_bsx;
        let assemblies = crate::skyrim_collision::bridge_constrained_assemblies(nif, LEGACY_HAVOK_UNIT_SCALE, one_system);
        if assemblies.converted > 0 {
            report.changes.push(format!(
                "Legacy constrained assembly: {} bodies -> FO4 bhkPhysicsSystem with constraints",
                assemblies.converted
            ));
        }
        report.warnings.extend(assemblies.warnings);
        let phantoms = crate::skyrim_collision::bridge_legacy_phantoms(nif, LEGACY_HAVOK_UNIT_SCALE);
        if phantoms.converted > 0 {
            ensure_root_havok_bsx_flag(nif, 0);
            report.changes.push(format!("Legacy phantoms: {} -> FO4 trigger bodies", phantoms.converted));
        }
        report.warnings.extend(phantoms.warnings);
    }
    let collision_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "bhkCollisionObject")
        .map(|block| block.block_id)
        .collect();
    if collision_ids.is_empty() {
        return;
    }

    let collision_intent = nif_collision_intent(nif);
    // Read before the strip; stepped flights the decode finds are added below.
    let mut source_stairs = crate::legacy_stairs::source_has_stairs_material(nif);
    // Nothing in this loop touches a `Children` list. A SCOL has thousands of collision objects,
    // and a parent map per object made its conversion quadratic.
    let parents = nif.parent_map();
    let visible = crate::skyrim_collision::VisibleFacets::new(collect_visible_facets(nif, &parents));
    let sequenced: HashSet<String> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "NiControllerSequence")
        .flat_map(|sequence| value_array(sequence.get_field("Controlled Blocks")))
        .filter_map(|entry| match entry {
            NifValue::Struct(fields) => fields.get("Node Name").and_then(nif_value_string).map(str::to_string),
            _ => None,
        })
        .collect();
    let mut pending = Vec::new();
    let mut remove = HashSet::new();
    for collision_id in collision_ids.iter().copied() {
        let Some(collision) = nif.get_block(collision_id).cloned() else {
            continue;
        };
        let Some(parent_ref) = field_ref(&collision, "Target").filter(|id| *id >= 0) else {
            report.warnings.push(format!(
                "bhkCollisionObject block {collision_id}: missing parent target; skipping"
            ));
            continue;
        };
        let Some(parent) = nif.get_block(parent_ref as usize).cloned() else {
            continue;
        };
        let dynamic_collision =
            legacy_dynamic_collision(nif, &collision, source_game, collision_intent);
        let animstatic = legacy_animstatic_collision(nif, &parents, &sequenced, &collision, source_game);
        let layer = field_ref(&collision, "Body")
            .and_then(|id| nif.get_block(usize::try_from(id).ok()?))
            .map_or(crate::fo76_collision::FO4_STATIC_LAYER, crate::skyrim_collision::fixed_body_layer);
        // The source shape chain is about to be stripped, so decode it now. A failure falls back to the
        // visible-mesh AABB rather than dropping collision.
        let decoded = if dynamic_collision.is_none() {
            let world = nif.world_transform_in(&parents, parent_ref as usize);
            decode_legacy_source_shape(nif, &collision, source_game, &parent, &visible, &world, report)
        } else {
            None
        };
        pending.push((
            parent_ref as usize,
            string_field(&parent, "Name").unwrap_or_default(),
            dynamic_collision,
            decoded,
            animstatic,
            layer,
        ));
        if let Some(parent_mut) = nif.blocks.get_mut(parent_ref as usize) {
            parent_mut.set_field("Collision Object", NifValue::Ref(-1));
        }
        collect_collision_subtree(nif, collision_id, &mut remove);
    }

    let mut stripped: Vec<usize> = remove.iter().copied().collect();
    stripped.sort_unstable();
    remove_blocks(nif, remove);

    // The installs below only append blocks (a stairs node under its parent included), so the
    // chain from a surviving parent to the root stays as it is here.
    let parents = nif.parent_map();
    let mut regenerated = 0usize;
    let mut dynamic = 0usize;
    let mut source_shapes = 0usize;
    let mut stairs = 0usize;
    let mut source_shape_bounds = None;
    for (parent_ref, parent_name, dynamic_collision, decoded, animstatic, layer) in pending {
        // By index, not name: a model can repeat one node name for every wall section.
        let Some(parent_id) = stripped
            .binary_search(&parent_ref)
            .is_err()
            .then(|| parent_ref - stripped.partition_point(|id| *id < parent_ref))
        else {
            report.warnings.push(format!(
                "Legacy collision parent {parent_name:?} not found after strip; skipping"
            ));
            continue;
        };
        let is_dynamic = dynamic_collision.is_some();
        let is_source_shape = decoded.is_some();
        let has_stairs = decoded
            .iter()
            .flatten()
            .any(|(_, material, _)| material.is_some_and(crate::legacy_stairs::is_stairs_material));
        source_stairs |= has_stairs;
        let decoded_bounds = decoded.as_ref().and_then(|bodies| {
            let world = nif.world_transform_in(&parents, parent_id);
            bodies
                .iter()
                .flat_map(|(shape, _, _)| crate::skyrim_collision::shape_vertices(shape))
                .map(|vertex| world.apply(vertex.map(|value| f64::from(value * HAVOK_SCALE))))
                .fold(None, grow_aabb)
        });
        let built = match (dynamic_collision, decoded) {
            (Some(spec), _) => {
                let vertices = collect_geometry_vertices(nif, parent_id);
                if vertices.len() < 3 {
                    report.warnings.push(format!(
                        "Node {parent_name:?} has no FO4 triangle geometry after strip; skipping FO4 collision regeneration"
                    ));
                    continue;
                }
                build_dynamic_legacy_collision(nif, parent_id, &vertices, spec)
            }
            (None, Some(bodies)) => {
                crate::skyrim_collision::install_fixed_collision(nif, parent_id, bodies, animstatic, layer)
            }
            (None, None) => {
                let vertices = collect_geometry_vertices(nif, parent_id);
                if vertices.len() < 3 {
                    report.warnings.push(format!(
                        "Node {parent_name:?} has no FO4 triangle geometry after strip; skipping FO4 collision regeneration"
                    ));
                    continue;
                }
                build_box_collision(nif, parent_id, &vertices, animstatic, layer)
                    .ok_or_else(|| "visible geometry has no collision volume".to_string())
            }
        };
        if built.is_ok() {
            ensure_root_havok_bsx_flag(nif, parent_id);
            regenerated += 1;
            if is_dynamic {
                dynamic += 1;
            }
            if is_source_shape {
                source_shapes += 1;
            }
            if has_stairs {
                stairs += 1;
            }
            if let Some([min, max]) = decoded_bounds {
                source_shape_bounds = grow_aabb(grow_aabb(source_shape_bounds, min), max);
            }
        } else if let Err(error) = built {
            report.warnings.push(format!(
                "Legacy collision parent {parent_name:?}: FO4 rebuild failed ({error})"
            ));
        }
    }

    report.changes.push(format!(
        "Legacy collision: stripped {} chain(s); regenerated {regenerated} FO4 collision object(s) ({dynamic} dynamic, {source_shapes} from source shapes, {} from visible-mesh AABB)",
        collision_ids.len(),
        regenerated.saturating_sub(dynamic + source_shapes),
    ));
    if stairs > 0 {
        report.changes.push(format!("Legacy collision: {stairs} object(s) carry FO4 stairs materials"));
    }
    report.legacy_source_stairs = source_stairs;
    if report.legacy_source_stairs && !crate::legacy_stairs::output_has_stairs(nif) {
        report.legacy_stairs_missing = true;
        report.warnings.push(
            "Legacy collision: the source has stairs but the FO4 collision has no stairs material on a walkable layer or STAIRHELPER body, so characters cannot climb them".to_string(),
        );
    }
    if let Some(collision) = source_shape_bounds
        && let Some(visible) = visible_world_aabb(nif)
    {
        let (collision_size, visible_size) = (aabb_diagonal(collision), aabb_diagonal(visible));
        if collision_size > 2.0 * visible_size {
            report.legacy_collision_oversized = true;
            report.warnings.push(format!(
                "Legacy collision: the FO4 collision spans {collision_size:.0} game units but the visible mesh only {visible_size:.0}, so it blocks space the player sees as empty"
            ));
        }
    }
}

type Aabb = [[f64; 3]; 2];

fn grow_aabb(aabb: Option<Aabb>, point: [f64; 3]) -> Option<Aabb> {
    let [mut min, mut max] = aabb.unwrap_or([point, point]);
    for axis in 0..3 {
        min[axis] = min[axis].min(point[axis]);
        max[axis] = max[axis].max(point[axis]);
    }
    Some([min, max])
}

fn aabb_diagonal([min, max]: Aabb) -> f64 {
    (0..3).map(|axis| (max[axis] - min[axis]).powi(2)).sum::<f64>().sqrt()
}

/// Render-mesh bounds in root space, game units.
fn visible_world_aabb(nif: &NifFile) -> Option<Aabb> {
    use crate::operations::nif_file_ext::Transform;
    use crate::schema::SCHEMA;
    let mut aabb = None;
    let mut visited = HashSet::new();
    let mut pending: Vec<(i32, Transform)> =
        nif.header.footer_roots.iter().map(|root| (*root, Transform::IDENTITY)).collect();
    while let Some((id, parent)) = pending.pop() {
        let Some(id) = usize::try_from(id).ok().filter(|id| visited.insert(*id)) else {
            continue;
        };
        let Some(block) = nif.get_block(id) else {
            continue;
        };
        let world = parent.compose(&Transform::from_block(block));
        if SCHEMA.is_subtype_of(&block.type_name, "BSTriShape") {
            let Some(NifValue::Array(vertices)) = block.get_field("Vertex Data") else {
                continue;
            };
            for vertex in vertices {
                if let NifValue::Struct(fields) = vertex
                    && let Some(position) = vec3_value(fields.get("Vertex"))
                {
                    aabb = grow_aabb(aabb, world.apply(position.map(f64::from)));
                }
            }
        } else if SCHEMA.is_subtype_of(&block.type_name, "NiNode") {
            pending.extend(ref_array(block.get_field("Children")).into_iter().map(|child| (child, world)));
        }
    }
    aabb
}

/// Decodes the source rigid body's real collision shape for FO3/FNV into the bodies to install, stairs split off; `None`
/// when the chain is unsupported so the caller can fall back to the visible-mesh AABB.
fn decode_legacy_source_shape(
    nif: &NifFile,
    collision: &NifBlock,
    source_game: &str,
    parent: &NifBlock,
    visible: &crate::skyrim_collision::VisibleFacets,
    world: &crate::operations::nif_file_ext::Transform,
    report: &mut ConvertFileReport,
) -> Option<Vec<crate::legacy_stairs::SplitBody>> {
    if !matches!(source_game, "fnv" | "fo3") {
        return None;
    }
    let body_id = field_ref(collision, "Body").filter(|id| *id >= 0)? as usize;
    match crate::skyrim_collision::decode_legacy_static_shape(
        nif,
        body_id,
        LEGACY_HAVOK_UNIT_SCALE,
        visible,
        world,
        parent.get_field("Children").is_some(),
    ) {
        Ok(bodies) => Some(bodies),
        Err(error) => {
            report.warnings.push(format!(
                "Legacy collision parent {:?}: source shape unsupported ({error}); using visible-mesh AABB",
                string_field(parent, "Name").unwrap_or_default()
            ));
            None
        }
    }
}

/// FO3/FNV gates, doors and shutters: a massless body on ANIMSTATIC, or a massless keyframed body whose NiNode (or an
/// ancestor) a controller sequence moves. Gate leaves often sit on TRANSPARENT_SMALL_ANIM (28); as static FO4 bodies they
/// pin the leaves shut.
fn legacy_animstatic_collision(
    nif: &NifFile,
    parents: &HashMap<usize, usize>,
    sequenced: &HashSet<String>,
    collision: &NifBlock,
    source_game: &str,
) -> bool {
    const SOURCE_KEYFRAMED_MOTION: u64 = 6;
    if !matches!(source_game, "fnv" | "fo3") {
        return false;
    }
    let Some(body) = field_ref(collision, "Body").filter(|id| *id >= 0).and_then(|id| nif.get_block(id as usize)) else {
        return false;
    };
    let Some(info) = struct_fields(body.get_field("Rigid Body Info:550_660")) else {
        return false;
    };
    if !value_f64(info.get("Mass")).is_some_and(|mass| mass.abs() <= f64::from(f32::EPSILON)) {
        return false;
    }
    let layer = struct_fields(info.get("Havok Filter")).and_then(|filter| value_u64(filter.get("Layer:FO")));
    if layer == Some(u64::from(FO4_ANIMSTATIC_LAYER)) {
        return true;
    }
    if value_u64(info.get("Motion System")) != Some(SOURCE_KEYFRAMED_MOTION) {
        return false;
    }
    let mut node = field_ref(collision, "Target").filter(|id| *id >= 0).map(|id| id as usize);
    while let Some(id) = node {
        if nif.get_block(id).and_then(|block| string_field(block, "Name")).is_some_and(|name| sequenced.contains(&name)) {
            return true;
        }
        node = parents.get(&id).copied();
    }
    false
}

fn legacy_dynamic_collision(
    nif: &NifFile,
    collision: &NifBlock,
    source_game: &str,
    intent: NifCollisionIntent,
) -> Option<LegacyDynamicCollision> {
    if !matches!(source_game, "fnv" | "fo3") || !intent.has_dynamic_bsx {
        return None;
    }
    let body_id = field_ref(collision, "Body").filter(|id| *id >= 0)? as usize;
    let body = nif.get_block(body_id)?;
    let info = struct_fields(body.get_field("Rigid Body Info:550_660"))?;
    let layer = struct_fields(info.get("Havok Filter"))
        .and_then(|filter| value_u64(filter.get("Layer:FO")))?;
    let motion_system = value_u64(info.get("Motion System"))?;
    let mass = value_f64(info.get("Mass"))? as f32;
    if !legacy_body_moves(layer, motion_system, mass) {
        return None;
    }
    // Constraints left here are ones the assembly bridge could not convert, so off the loose-object
    // layers a link let go of its chain or hinge (swinging traps, the mop) stays static.
    if !matches!(layer, 4..=6) && nif.blocks.iter().any(|block| block.type_name.ends_with("Constraint")) {
        return None;
    }

    let scale = LEGACY_HAVOK_UNIT_SCALE;
    // A plain bhkRigidBody's Translation/Rotation are saved runtime state the engine ignores; only bhkRigidBodyT uses them.
    let transformed = body.type_name == "bhkRigidBodyT";
    let position = vec4_value(info.get("Translation")).filter(|_| transformed).unwrap_or([0.0; 4]);
    let position = [
        position[0] * scale,
        position[1] * scale,
        position[2] * scale,
        position[3],
    ];
    let orientation = vec4_value(info.get("Rotation")).filter(|_| transformed).unwrap_or([0.0, 0.0, 0.0, 1.0]);
    let shape = field_ref(body, "Shape")
        .filter(|id| *id >= 0)
        .and_then(|id| nif.get_block(id as usize))
        .and_then(|shape| match shape.type_name.as_str() {
            "bhkSphereShape" => value_f64(shape.get_field("Radius"))
                .map(|radius| MultiBodyShape::Sphere { radius: radius as f32 * scale, position: [0.0; 3] }),
            _ => None,
        });

    Some(LegacyDynamicCollision {
        shape,
        position,
        orientation,
        mass,
        friction: value_f64(info.get("Friction")).unwrap_or(0.5) as f32,
        restitution: value_f64(info.get("Restitution")).unwrap_or(0.4) as f32,
    })
}

/// FO3/FNV move a body by its motion system and mass, whatever layer it is on: thrown and dropped objects sit on WEAPON(5) /
/// PROJECTILE(6), carts on PROPS(10), gore and wreck pieces on DEBRIS(19, 20). STATIC(1), ANIMSTATIC(2) and
/// NONCOLLIDABLE(15) bodies stay as they are, and so do the KEYFRAMED(6), FIXED(7) and CHARACTER(9) motion systems.
fn legacy_body_moves(layer: u64, motion_system: u64, mass: f32) -> bool {
    const LEGACY_DYNAMIC_MOTION_SYSTEMS: [u64; 6] = [1, 2, 3, 4, 5, 8];
    !matches!(layer, 1 | 2 | 15)
        && LEGACY_DYNAMIC_MOTION_SYSTEMS.contains(&motion_system)
        && mass.is_finite()
        && mass > 0.0
}

fn struct_fields(value: Option<&NifValue>) -> Option<&IndexMap<String, NifValue>> {
    match value? {
        NifValue::Struct(fields) => Some(fields),
        _ => None,
    }
}

fn vec4_value(value: Option<&NifValue>) -> Option<[f32; 4]> {
    match value? {
        NifValue::Vec4(value) | NifValue::Color4(value) => Some(*value),
        NifValue::Struct(fields) => Some([
            value_f64(fields.get("x"))? as f32,
            value_f64(fields.get("y"))? as f32,
            value_f64(fields.get("z"))? as f32,
            value_f64(fields.get("w"))? as f32,
        ]),
        _ => None,
    }
}

fn collect_collision_subtree(nif: &NifFile, root_id: usize, out: &mut HashSet<usize>) {
    if !out.insert(root_id) {
        return;
    }
    let Some(block) = nif.get_block(root_id) else {
        return;
    };
    for field_name in ["Body", "Data", "Shape", "Sub Shapes", "Strips Data"] {
        let Some(value) = block.get_field(field_name) else {
            continue;
        };
        match value {
            NifValue::Ref(id) if *id >= 0 => collect_collision_subtree(nif, *id as usize, out),
            NifValue::Int(id) if *id >= 0 => collect_collision_subtree(nif, *id as usize, out),
            NifValue::UInt(id) => collect_collision_subtree(nif, *id as usize, out),
            NifValue::Array(items) => {
                for item in items {
                    if let Some(id) = value_ref(Some(item)).filter(|id| *id >= 0) {
                        collect_collision_subtree(nif, id as usize, out);
                    }
                }
            }
            _ => {}
        }
    }
}

fn build_dynamic_legacy_collision(
    nif: &mut NifFile,
    parent_id: usize,
    vertices: &[[f32; 3]],
    spec: LegacyDynamicCollision,
) -> Result<(), String> {
    let LegacyDynamicCollision {
        shape,
        position,
        orientation,
        mass,
        friction,
        restitution,
    } = spec;
    let (shape, position, orientation) = match shape {
        Some(shape) => (shape, position, orientation),
        None => (
            box_collision_shape(vertices)
                .ok_or_else(|| "visible geometry has no collision volume".to_string())?,
            [0.0; 4],
            [0.0, 0.0, 0.0, 1.0],
        ),
    };
    let bodies = [crate::skyrim_collision::fo4_buildable_shape(shape, false)?];
    let material_crcs = [None];
    let body_metas = [BodyMeta {
        collision_filter_info: None,
        filter_verbatim: false,
        body_flags_verbatim: false,
        layer: FO4_CLUTTER_LAYER,
        body_flags: None,
        material_flags: None,
        material_trigger_type: None,
        contact_material: None,
        source_motion: None,
        position,
        orientation,
        motion_type: BodyMotionType::Static,
        body_mass: Some(mass),
        mass_distribution: None,
        dynamic: None,
    }];
    let options = BuildOptions {
        friction,
        restitution,
        layer: FO4_CLUTTER_LAYER,
        mass,
        convex_radius: DEFAULT_COLLISION_RADIUS as f32,
        materials: Vec::new(),
        user_data: None,
        body_props_raw: None,
        mass_distribution: None,
    };
    let diagnostic_context = format!("legacy dynamic collision parent block {parent_id}");
    let blob = build_validated_np_blob(
        &bodies,
        &material_crcs,
        &body_metas,
        &options,
        None,
        &diagnostic_context,
    )?;

    let mut physics_fields = IndexMap::new();
    physics_fields.insert(
        "Binary Data".to_string(),
        crate::cloth::bytes_to_byte_array(blob.as_slice()),
    );
    let physics_id = nif.add_block("bhkPhysicsSystem", Some(physics_fields));

    let mut collision_fields = IndexMap::new();
    collision_fields.insert("Flags".to_string(), NifValue::UInt(0x80));
    collision_fields.insert("Target".to_string(), NifValue::Ref(parent_id as i32));
    collision_fields.insert("Data".to_string(), NifValue::Ref(physics_id as i32));
    collision_fields.insert("Body ID".to_string(), NifValue::UInt(0));
    let collision_id = nif.add_block("bhkNPCollisionObject", Some(collision_fields));
    nif.blocks[parent_id].set_field("Collision Object", NifValue::Ref(collision_id as i32));
    Ok(())
}

fn build_box_collision(
    nif: &mut NifFile,
    parent_id: usize,
    vertices: &[[f32; 3]],
    animstatic: bool,
    layer: u8,
) -> Option<()> {
    let shape = box_collision_shape(vertices)?;
    crate::skyrim_collision::install_fixed_collision(nif, parent_id, vec![(shape, None, false)], animstatic, layer).ok()
}

fn box_collision_shape(vertices: &[[f32; 3]]) -> Option<MultiBodyShape> {
    if vertices.is_empty() {
        return None;
    }
    let mut mins = vertices[0];
    let mut maxs = vertices[0];
    for vertex in vertices.iter().skip(1) {
        for axis in 0..3 {
            mins[axis] = mins[axis].min(vertex[axis]);
            maxs[axis] = maxs[axis].max(vertex[axis]);
        }
    }
    let mins = mins.map(|value| value / HAVOK_SCALE);
    let maxs = maxs.map(|value| value / HAVOK_SCALE);
    let box_vertices = vec![
        [mins[0], mins[1], mins[2]],
        [maxs[0], mins[1], mins[2]],
        [mins[0], maxs[1], mins[2]],
        [maxs[0], maxs[1], mins[2]],
        [mins[0], mins[1], maxs[2]],
        [maxs[0], mins[1], maxs[2]],
        [mins[0], maxs[1], maxs[2]],
        [maxs[0], maxs[1], maxs[2]],
    ];
    Some(MultiBodyShape::Polytope {
        vertices: box_vertices,
    })
}

/// Render-mesh facets in root space and FO4 Havok units, used to decide which way a converted collision surface faces.
/// Runs after `strips_to_tri_shape`, so the geometry is already `BSTriShape`.
fn collect_visible_facets(nif: &NifFile, parents: &HashMap<usize, usize>) -> Vec<crate::skyrim_collision::VisibleFacet> {
    let mut facets = Vec::new();
    for block in &nif.blocks {
        if !matches!(
            block.type_name.as_str(),
            "BSTriShape" | "BSSubIndexTriShape"
        ) {
            continue;
        }
        let world = nif.world_transform_in(parents, block.block_id);
        let vertices: Vec<[f32; 3]> = value_slice(block.get_field("Vertex Data"))
            .iter()
            .filter_map(|vertex| match vertex {
                NifValue::Struct(fields) => fields
                    .get("Vertex")
                    .and_then(|value| vec3_value(Some(value))),
                _ => None,
            })
            .map(|vertex| world.apply(vertex.map(f64::from)).map(|value| value as f32 / HAVOK_SCALE))
            .collect();
        if vertices.len() < 3 {
            continue;
        }
        for triangle in value_slice(block.get_field("Triangles")) {
            let NifValue::Struct(fields) = triangle else {
                continue;
            };
            let indices = ["v1", "v2", "v3"]
                .into_iter()
                .filter_map(|key| value_usize(fields.get(key)?))
                .collect::<Vec<_>>();
            if indices.len() != 3 || indices.iter().any(|index| *index >= vertices.len()) {
                continue;
            }
            let (a, b, c) = (
                vertices[indices[0]],
                vertices[indices[1]],
                vertices[indices[2]],
            );
            let edge1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let edge2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let normal = [
                edge1[1] * edge2[2] - edge1[2] * edge2[1],
                edge1[2] * edge2[0] - edge1[0] * edge2[2],
                edge1[0] * edge2[1] - edge1[1] * edge2[0],
            ];
            if !normal.iter().all(|value| value.is_finite())
                || normal.iter().all(|value| *value == 0.0)
            {
                continue;
            }
            facets.push(crate::skyrim_collision::VisibleFacet { corners: [a, b, c], normal });
        }
    }
    facets
}

/// Geometry vertices in `parent_id`'s space, where the collision body lives.
fn collect_geometry_vertices(nif: &NifFile, parent_id: usize) -> Vec<[f32; 3]> {
    use crate::operations::nif_file_ext::Transform;
    let mut vertices = Vec::new();
    let mut visited = HashSet::new();
    collect_geometry_vertices_inner(nif, parent_id, Transform::IDENTITY, &mut visited, &mut vertices);
    vertices
}

fn collect_geometry_vertices_inner(
    nif: &NifFile,
    block_id: usize,
    to_parent: crate::operations::nif_file_ext::Transform,
    visited: &mut HashSet<usize>,
    out: &mut Vec<[f32; 3]>,
) {
    use crate::operations::nif_file_ext::Transform;
    if !visited.insert(block_id) {
        return;
    }
    let Some(block) = nif.get_block(block_id) else {
        return;
    };
    if matches!(
        block.type_name.as_str(),
        "BSTriShape" | "BSSubIndexTriShape"
    ) {
        for vertex in block.vertex_data().iter() {
            let Some(NifValue::Struct(fields)) = Some(vertex) else {
                continue;
            };
            if let Some(position) = fields
                .get("Vertex")
                .and_then(|value| vec3_value(Some(value)))
            {
                out.push(to_parent.apply(position.map(f64::from)).map(|value| value as f32));
            }
        }
        return;
    }
    if !is_node_type(&block.type_name) {
        return;
    }
    for child_id in ref_array(block.get_field("Children")) {
        if child_id >= 0
            && let Some(child) = nif.get_block(child_id as usize)
        {
            let to_parent = to_parent.compose(&Transform::from_block(child));
            collect_geometry_vertices_inner(nif, child_id as usize, to_parent, visited, out);
        }
    }
}

fn is_node_type(type_name: &str) -> bool {
    matches!(
        type_name,
        "NiNode"
            | "BSFadeNode"
            | "BSLeafAnimNode"
            | "BSOrderedNode"
            | "NiBillboardNode"
            | "NiSwitchNode"
    )
}

#[cfg(test)]
fn find_node_by_name_and_type(nif: &NifFile, name: &str, type_name: &str) -> Option<usize> {
    nif.blocks
        .iter()
        .find(|block| {
            block.type_name == type_name && string_field(block, "Name").unwrap_or_default() == name
        })
        .map(|block| block.block_id)
}

fn is_dynamic_weapon_entry(entry: &CollisionPlanEntry) -> bool {
    entry.nif_collision_intent.is_weapon_model
        && entry.source_metadata.is_dynamic
        && !entry.in_multi_body_assembly
        && entry.planned.layer == FO4_CLUTTER_LAYER
}

const FO4_DEBRIS_SMALL_LAYER: u8 = 19;

fn is_dynamic_debris_entry(entry: &CollisionPlanEntry) -> bool {
    let source = entry.source_metadata;
    source.layer == Some(FO4_DEBRIS_SMALL_LAYER)
        && source.motion_type == Some(2)
        && source.is_dynamic
        && entry.planned.layer == FO4_CLUTTER_LAYER
        && !entry.in_multi_body_assembly
        && matches!(entry.planned.shape,
            MultiBodyShape::SourcePolytope { .. } | MultiBodyShape::SourceConvex { .. }
            | MultiBodyShape::Triangle { .. } | MultiBodyShape::Capsule { .. } | MultiBodyShape::Sphere { .. })
}

/// The layer written into the FO4 body. Planning keeps dynamic bodies on CLUTTER, but vanilla weapon parts are dynamic on
/// WEAPON (5), as are the FO76 sources, and a CLUTTER part is left hanging in the air when the assembled gun is dropped.
fn fo4_body_layer(entry: &CollisionPlanEntry) -> u8 {
    if is_dynamic_weapon_entry(entry) {
        FO4_WEAPON_LAYER
    } else if is_dynamic_debris_entry(entry) {
        FO4_DEBRIS_SMALL_LAYER
    } else {
        entry.planned.layer
    }
}

fn ensure_rebuilt_collision_bsx_flags(nif: &mut NifFile, entry: &CollisionPlanEntry) {
    // FO4 weapons pair a dynamic body with BSX Dynamic (194 on every vanilla
    // melee weapon); FO76 weapon BSX omits it because the body was static.
    let flags = if is_dynamic_weapon_entry(entry) {
        BSX_HAVOK_FLAG | BSX_DYNAMIC_FLAG
    } else {
        BSX_HAVOK_FLAG
    };
    ensure_root_bsx_flags(nif, entry.parent_id, flags);
}

pub(crate) fn ensure_root_havok_bsx_flag(nif: &mut NifFile, node_id: usize) {
    ensure_root_bsx_flags(nif, node_id, BSX_HAVOK_FLAG);
}

fn ensure_root_bsx_flags(nif: &mut NifFile, node_id: usize, flags: u64) {
    let root_id = scene_root_id(nif, node_id);
    let mut extra_ids = nif
        .get_block(root_id)
        .and_then(|root| root.get_field("Extra Data List"))
        .map(|value| ref_array(Some(value)))
        .unwrap_or_default();
    for extra_id in extra_ids.iter().copied().filter(|id| *id >= 0) {
        let Some(extra) = nif.blocks.get_mut(extra_id as usize) else {
            continue;
        };
        if extra.type_name == "BSXFlags" {
            let current = value_u64(extra.get_field("Integer Data")).unwrap_or(0);
            extra.set_field("Integer Data", NifValue::UInt(current | flags));
            return;
        }
    }

    let mut fields = IndexMap::new();
    fields.insert("Name".to_string(), NifValue::String("BSX".to_string()));
    fields.insert("Integer Data".to_string(), NifValue::UInt(flags));
    let bsx_id = nif.add_block("BSXFlags", Some(fields));
    extra_ids.push(bsx_id as i32);
    let extra_count = extra_ids.len();
    if let Some(root) = nif.blocks.get_mut(root_id) {
        root.set_field(
            "Extra Data List",
            NifValue::Array(extra_ids.into_iter().map(NifValue::Ref).collect()),
        );
        root.set_field("Num Extra Data List", NifValue::UInt(extra_count as u64));
    }
}

const BSX_HAVOK_FLAG: u64 = 0x02;

fn deduplicate_fo76_exact_vertices(nif: &mut NifFile, report: &mut ConvertFileReport) {
    enum VertexBucket {
        One(usize),
        Collisions(Vec<usize>),
    }

    let skin_use_counts = nif
        .blocks
        .iter()
        .filter(|block| {
            matches!(
                block.type_name.as_str(),
                "BSTriShape" | "BSSubIndexTriShape" | "BSMeshLODTriShape"
            )
        })
        .filter_map(|shape| field_ref(shape, "Skin").filter(|skin| *skin >= 0))
        .fold(HashMap::<i32, usize>::new(), |mut counts, skin| {
            *counts.entry(skin).or_default() += 1;
            counts
        });
    // Their BSPositionData lists every vertex, and the game takes its triangle indices at Num Vertices * 6.
    let emitter_shape_ids = particle_emitter_shape_ids(nif);
    let shape_ids = nif
        .blocks
        .iter()
        .filter(|block| {
            matches!(
                block.type_name.as_str(),
                "BSTriShape" | "BSSubIndexTriShape" | "BSMeshLODTriShape"
            )
        })
        .map(|block| block.block_id)
        .filter(|id| !emitter_shape_ids.contains(id))
        .collect::<Vec<_>>();
    let mut shapes = 0usize;
    let mut removed = 0usize;
    let mut skipped_shared_skin = 0usize;

    for shape_id in shape_ids {
        let shape = &nif.blocks[shape_id];
        let has_array_values = |field| matches!(shape.get_field(field), Some(NifValue::Array(values)) if !values.is_empty());
        if has_array_values("Particle Vertices")
            || has_array_values("Particle Normals")
            || has_array_values("Vertices")
        {
            continue;
        }
        let skin_id = field_ref(shape, "Skin").filter(|skin| *skin >= 0);
        if skin_id.is_some_and(|skin| skin_use_counts.get(&skin).copied().unwrap_or(0) > 1) {
            skipped_shared_skin += 1;
            continue;
        }
        // Geometry the reader left serialized: equal bytes are equal vertices, and the other way
        // round, so the same vertices merge as on the decoded path below.
        let serialized = shape
            .raw_vertex_data()
            .zip(shape.raw_triangles())
            .filter(|((_, layout), _)| layout.stride() > 0);
        if let Some(((raw_vertices, layout), raw_triangles)) = serialized {
            let stride = layout.stride();
            let old_vertex_count = raw_vertices.len() / stride;
            let Some((unique, vertex_remap)) = deduplicate_serialized_vertices(raw_vertices, stride) else {
                continue;
            };
            let mut triangles = raw_triangles.to_vec();
            for index in triangles.chunks_exact_mut(2) {
                if let Some(unique_id) = vertex_remap.get(usize::from(u16::from_le_bytes([index[0], index[1]]))) {
                    index.copy_from_slice(&(*unique_id as u16).to_le_bytes());
                }
            }
            let (unique_count, triangle_count) = (unique.len() / stride, triangles.len() / 6);
            finish_exact_vertex_dedup(
                nif,
                shape_id,
                skin_id,
                &vertex_remap,
                (NifValue::Bytes(unique), unique_count),
                (NifValue::Bytes(triangles), triangle_count),
            );
            shapes += 1;
            removed += old_vertex_count - unique_count;
            continue;
        }
        // One of the two fields was replaced by an array: decode the other and take the decoded path.
        nif.blocks[shape_id].inflate_geometry();
        let shape = &nif.blocks[shape_id];
        let Some(NifValue::Array(vertices)) = shape.get_field("Vertex Data") else {
            continue;
        };
        if vertices.len() < 2 {
            continue;
        }
        let old_vertex_count = vertices.len();
        let mut unique_source_indices = Vec::with_capacity(vertices.len());
        let mut buckets = HashMap::<u64, VertexBucket>::with_capacity(vertices.len());
        let mut vertex_remap = Vec::with_capacity(vertices.len());
        for (source_id, vertex) in vertices.iter().enumerate() {
            let hash = conversion_value_hash(vertex);
            let unique_id = match buckets.entry(hash) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let unique_id = unique_source_indices.len();
                    unique_source_indices.push(source_id);
                    entry.insert(VertexBucket::One(unique_id));
                    unique_id
                }
                std::collections::hash_map::Entry::Occupied(entry) => {
                    let bucket = entry.into_mut();
                    match bucket {
                        VertexBucket::One(candidate) => {
                            let first = *candidate;
                            if &vertices[unique_source_indices[first]] == vertex {
                                first
                            } else {
                                let unique_id = unique_source_indices.len();
                                unique_source_indices.push(source_id);
                                *bucket = VertexBucket::Collisions(vec![first, unique_id]);
                                unique_id
                            }
                        }
                        VertexBucket::Collisions(candidates) => candidates
                            .iter()
                            .copied()
                            .find(|candidate| {
                                &vertices[unique_source_indices[*candidate]] == vertex
                            })
                            .unwrap_or_else(|| {
                                let unique_id = unique_source_indices.len();
                                unique_source_indices.push(source_id);
                                candidates.push(unique_id);
                                unique_id
                            }),
                    }
                }
            };
            vertex_remap.push(unique_id);
        }
        let duplicate_count = old_vertex_count - unique_source_indices.len();
        if duplicate_count == 0 {
            continue;
        }
        let vertices = match nif.blocks[shape_id].get_field_mut("Vertex Data") {
            Some(NifValue::Array(vertices)) => std::mem::take(vertices),
            _ => unreachable!("vertex data was validated as an array"),
        };
        let mut retained = unique_source_indices.into_iter();
        let mut next_retained = retained.next();
        let unique = vertices
            .into_iter()
            .enumerate()
            .filter_map(|(source_id, vertex)| {
                (next_retained == Some(source_id)).then(|| {
                    next_retained = retained.next();
                    vertex
                })
            })
            .collect::<Vec<_>>();

        let mut triangles = match nif.blocks[shape_id].get_field_mut("Triangles") {
            Some(NifValue::Array(triangles)) => std::mem::take(triangles),
            _ => Vec::new(),
        };
        for triangle in &mut triangles {
            remap_triangle_vertex_indices(triangle, &vertex_remap);
        }
        let (unique_count, triangle_count) = (unique.len(), triangles.len());
        finish_exact_vertex_dedup(
            nif,
            shape_id,
            skin_id,
            &vertex_remap,
            (NifValue::Array(unique), unique_count),
            (NifValue::Array(triangles), triangle_count),
        );
        shapes += 1;
        removed += duplicate_count;
    }

    if removed > 0 {
        report.changes.push(format!(
            "Exact vertex deduplication: collapsed {removed} full-payload duplicate(s) across {shapes} shape(s)"
        ));
    }
    if skipped_shared_skin > 0 {
        report.warnings.push(format!(
            "Exact vertex deduplication skipped {skipped_shared_skin} shape(s) sharing a skin object; independent vertex remaps would be ambiguous"
        ));
    }
}

/// The first occurrence of each distinct `stride`-byte vertex, in order, and each vertex's index
/// among them; `None` when no two vertices are equal.
fn deduplicate_serialized_vertices(vertices: &[u8], stride: usize) -> Option<(Vec<u8>, Vec<usize>)> {
    let mut unique_ids = rustc_hash::FxHashMap::<&[u8], usize>::default();
    let mut unique = Vec::with_capacity(vertices.len());
    let mut vertex_remap = Vec::with_capacity(vertices.len() / stride);
    for vertex in vertices.chunks_exact(stride) {
        let next_id = unique_ids.len();
        let unique_id = *unique_ids.entry(vertex).or_insert(next_id);
        if unique_id == next_id {
            unique.extend_from_slice(vertex);
        }
        vertex_remap.push(unique_id);
    }
    (unique_ids.len() < vertex_remap.len()).then(|| {
        unique.shrink_to_fit();
        (unique, vertex_remap)
    })
}

fn finish_exact_vertex_dedup(
    nif: &mut NifFile,
    shape_id: usize,
    skin_id: Option<i32>,
    vertex_remap: &[usize],
    (unique, unique_count): (NifValue, usize),
    (triangles, triangle_count): (NifValue, usize),
) {
    if let Some(skin_id) = skin_id {
        for partition_id in reachable_skin_partition_ids(nif, skin_id as usize) {
            if let Some(partition) = nif.blocks.get_mut(partition_id) {
                for value in partition.fields.values_mut() {
                    remap_skin_vertex_maps(value, vertex_remap);
                }
            }
        }
    }

    let shape = &mut nif.blocks[shape_id];
    shape.set_field("Num Vertices", NifValue::UInt(unique_count as u64));
    shape.set_field("Vertex Data", unique);
    shape.set_field("Triangles", triangles);
    if shape.get_field("Data Size").is_some() {
        let stride_words = value_u64(shape.get_field("Vertex Desc")).unwrap_or(0) & 0x0f;
        let data_size = stride_words * 4 * unique_count as u64 + triangle_count as u64 * 6;
        shape.set_field("Data Size", NifValue::UInt(data_size));
    }
}

fn conversion_value_hash(value: &NifValue) -> u64 {
    let mut hasher = DefaultHasher::new();
    hash_conversion_value(value, &mut hasher);
    hasher.finish()
}

fn hash_conversion_value(value: &NifValue, hasher: &mut DefaultHasher) {
    std::mem::discriminant(value).hash(hasher);
    match value {
        NifValue::Null => {}
        NifValue::Bool(value) => value.hash(hasher),
        NifValue::Int(value) => value.hash(hasher),
        NifValue::UInt(value) => value.hash(hasher),
        NifValue::Float(value) => value.to_bits().hash(hasher),
        NifValue::FloatNan(value) => value.hash(hasher),
        NifValue::String(value) | NifValue::Char(value) => value.hash(hasher),
        NifValue::Ref(value) => value.hash(hasher),
        NifValue::Vec3(values) | NifValue::Color3(values) => {
            for value in values {
                value.to_bits().hash(hasher);
            }
        }
        NifValue::Vec4(values) | NifValue::Color4(values) | NifValue::Quaternion(values) => {
            for value in values {
                value.to_bits().hash(hasher);
            }
        }
        NifValue::Matrix33(values) => {
            for row in values {
                for value in row {
                    value.to_bits().hash(hasher);
                }
            }
        }
        NifValue::Matrix44(values) => {
            for row in values {
                for value in row {
                    value.to_bits().hash(hasher);
                }
            }
        }
        NifValue::Array(values) => {
            values.len().hash(hasher);
            for value in values {
                hash_conversion_value(value, hasher);
            }
        }
        NifValue::Struct(fields) => {
            fields.len().hash(hasher);
            for (key, value) in fields {
                key.hash(hasher);
                hash_conversion_value(value, hasher);
            }
        }
        NifValue::Bytes(values) => values.hash(hasher),
    }
}

fn remap_triangle_vertex_indices(value: &mut NifValue, vertex_remap: &[usize]) {
    let NifValue::Struct(fields) = value else {
        return;
    };
    for (field, index) in fields.iter_mut() {
        if matches!(field.split(':').next(), Some("v1" | "v2" | "v3")) {
            remap_numeric_vertex_index(index, vertex_remap);
        } else {
            remap_triangle_vertex_indices(index, vertex_remap);
        }
    }
}

fn remap_numeric_vertex_index(value: &mut NifValue, vertex_remap: &[usize]) {
    match value {
        NifValue::Int(index) if *index >= 0 && (*index as usize) < vertex_remap.len() => {
            *index = vertex_remap[*index as usize] as i64;
        }
        NifValue::UInt(index) if (*index as usize) < vertex_remap.len() => {
            *index = vertex_remap[*index as usize] as u64;
        }
        _ => {}
    }
}

fn reachable_skin_partition_ids(nif: &NifFile, skin_id: usize) -> Vec<usize> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut pending = vec![skin_id];
    while let Some(block_id) = pending.pop() {
        if block_id >= nif.blocks.len() || !seen.insert(block_id) {
            continue;
        }
        let block = &nif.blocks[block_id];
        if block.type_name == "NiSkinPartition" {
            found.push(block_id);
        }
        pending.extend(
            conversion_block_refs(block)
                .into_iter()
                .filter_map(|reference| usize::try_from(reference).ok()),
        );
    }
    found
}

fn remap_skin_vertex_maps(value: &mut NifValue, vertex_remap: &[usize]) {
    match value {
        NifValue::Struct(fields) => {
            for (field, value) in fields {
                if field.split(':').next() == Some("Vertex Map") {
                    if let NifValue::Array(indices) = value {
                        for index in indices {
                            remap_numeric_vertex_index(index, vertex_remap);
                        }
                    }
                } else {
                    remap_skin_vertex_maps(value, vertex_remap);
                }
            }
        }
        NifValue::Array(values) => {
            for value in values {
                remap_skin_vertex_maps(value, vertex_remap);
            }
        }
        _ => {}
    }
}

fn normalize_fo76_vertex_color_shader_flags(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let counts = shader_vertex_color_counts(nif);
    let mut added = 0usize;
    let mut removed = 0usize;
    for (shader_id, (total, with_colors)) in counts {
        let Some(shader) = nif.blocks.get_mut(shader_id) else {
            continue;
        };
        let old_flags2 = value_u64(shader.get_field("Shader Flags 2")).unwrap_or(0);
        let new_flags2 = if with_colors > 0 {
            old_flags2 | u64::from(SLSF2_VERTEX_COLORS)
        } else {
            old_flags2 & !u64::from(SLSF2_VERTEX_COLORS)
        };
        if new_flags2 != old_flags2 {
            shader.set_field("Shader Flags 2", NifValue::UInt(new_flags2));
            if shader.fields.contains_key("Shader Flags 2:FO4") {
                shader
                    .fields
                    .insert("Shader Flags 2:FO4".to_string(), NifValue::UInt(new_flags2));
            }
            if new_flags2 & u64::from(SLSF2_VERTEX_COLORS) != 0 {
                added += 1;
            } else {
                removed += 1;
            }
        }
        if with_colors == 0 {
            let old_flags1 = value_u64(shader.get_field("Shader Flags 1")).unwrap_or(0);
            let new_flags1 = old_flags1 & !SLSF1_VERTEX_ALPHA;
            if new_flags1 != old_flags1 {
                shader.set_field("Shader Flags 1", NifValue::UInt(new_flags1));
                if shader.fields.contains_key("Shader Flags 1:FO4") {
                    shader
                        .fields
                        .insert("Shader Flags 1:FO4".to_string(), NifValue::UInt(new_flags1));
                }
            }
        }
        if with_colors > 0 && with_colors < total {
            report.warnings.push(format!(
                "Shader block {shader_id} is shared by FO4 geometry with and without vertex colors; Vertex_Colors was enabled"
            ));
        }
    }
    if added + removed > 0 {
        report.changes.push(format!(
            "Vertex-color shader contract: enabled {added}, disabled {removed} shader flag(s)"
        ));
    }
}

fn normalize_fo76_bsx_contract(nif: &mut NifFile, report: &mut ConvertFileReport) {
    // Switch-node flora authors External Emit only on BSX, so the shader graph
    // cannot reconstruct that runtime intent after the flag is stripped.
    let has_authored_external_emit = nif.blocks.iter().any(|block| {
        block.type_name == "BSXFlags"
            && value_u64(block.get_field("Integer Data")).unwrap_or(0) & BSX_EXTERNAL_EMIT_FLAG != 0
    });
    let has_bounds = nif
        .blocks
        .iter()
        .any(|block| crate::schema::SCHEMA.is_subtype_of(&block.type_name, "BSBound"));
    let has_controllers = nif
        .blocks
        .iter()
        .any(|block| crate::schema::SCHEMA.is_subtype_of(&block.type_name, "NiTimeController"));
    let has_addons = nif
        .blocks
        .iter()
        .any(|block| block.type_name == "BSValueNode");
    // FO4/FO76 express a ragdoll as one `bhkRagdollSystem` holding an embedded Havok blob, not as the `bhkConstraint` blocks
    // Skyrim-era NIFs use, so the legacy clauses alone can never fire on an FO4-format skeleton.
    let has_ragdoll = nif.blocks.iter().any(|block| {
        block.type_name == "bhkRagdollSystem"
            || crate::schema::SCHEMA.is_subtype_of(&block.type_name, "bhkConstraint")
            || crate::schema::SCHEMA.is_subtype_of(&block.type_name, "bhkBallSocketConstraintChain")
    });
    let has_marker = nif.blocks.iter().any(|block| {
        string_field(block, "Name")
            .is_some_and(|name| name.to_ascii_lowercase().contains("editormarker"))
    });
    let has_external_emittance = nif.blocks.iter().any(|block| {
        crate::schema::SCHEMA.is_subtype_of(&block.type_name, "BSShaderProperty")
            && value_u64(block.get_field("Shader Flags 1")).unwrap_or(0) & SLSF1_EXTERNAL_EMITTANCE
                != 0
    });

    let mut structural = 0u64;
    if (has_controllers || has_addons) && !has_bounds {
        structural |= BSX_ANIMATED_FLAG;
    }
    if has_live_collision_object(nif) {
        structural |= BSX_HAVOK_FLAG;
    }
    if has_ragdoll {
        structural |= BSX_RAGDOLL_FLAG;
    }
    if has_addons {
        structural |= BSX_ADDON_FLAG;
    }
    if has_marker {
        structural |= BSX_EDITOR_MARKER_FLAG;
    }
    if has_authored_external_emit || has_external_emittance {
        structural |= BSX_EXTERNAL_EMIT_FLAG;
    }

    // Ragdoll is added structurally but never cleared: vanilla FO4 ships actor skeletons carrying the flag with no ragdoll
    // blocks at all, so an authored bit is intent we cannot re-derive.
    let managed = BSX_ANIMATED_FLAG
        | BSX_HAVOK_FLAG
        | BSX_ADDON_FLAG
        | BSX_EDITOR_MARKER_FLAG
        | BSX_EXTERNAL_EMIT_FLAG;
    let bsx_ids = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSXFlags")
        .map(|block| block.block_id)
        .collect::<Vec<_>>();
    if bsx_ids.is_empty() {
        if structural != 0 {
            let root_id = nif
                .header
                .footer_roots
                .iter()
                .copied()
                .find(|root| *root >= 0)
                .map(|root| root as usize)
                .unwrap_or(0);
            ensure_root_bsx_flags(nif, root_id, structural);
            report.changes.push(format!(
                "BSX target contract: added missing flags {structural}"
            ));
        }
        return;
    }

    let mut remove = HashSet::new();
    let mut changes = Vec::new();
    for block_id in bsx_ids {
        let block = &mut nif.blocks[block_id];
        let current = value_u64(block.get_field("Integer Data")).unwrap_or(0);
        let desired = (current & !managed) | structural;
        if desired == 0 {
            remove.insert(block_id);
            changes.push(format!("{current}->removed"));
            continue;
        }
        block.set_field("Name", NifValue::String("BSX".to_string()));
        if desired != current {
            block.set_field("Integer Data", NifValue::UInt(desired));
            changes.push(format!("{current}->{desired}"));
        }
    }
    detach_extra_data_refs(nif, &remove);
    remove_blocks(nif, remove);
    if !changes.is_empty() {
        report.changes.push(format!(
            "BSX target contract: normalized {}",
            changes.join(", ")
        ));
    }
}

fn reconcile_havok_bsx_flags(nif: &mut NifFile, report: &mut ConvertFileReport) {
    if has_live_collision_object(nif) {
        return;
    }

    let mut cleared = 0usize;
    for block in nif.blocks.iter_mut() {
        if block.type_name != "BSXFlags" {
            continue;
        }
        let current = value_u64(block.get_field("Integer Data")).unwrap_or(0);
        if current & BSX_HAVOK_FLAG == 0 {
            continue;
        }
        block.set_field("Integer Data", NifValue::UInt(current & !BSX_HAVOK_FLAG));
        cleared += 1;
    }

    if cleared > 0 {
        report.warnings.push(format!(
            "Havok/BSX: cleared stale Havok flag from {cleared} BSXFlags block(s); no live collision object remains after conversion"
        ));
    }
}

fn has_live_collision_object(nif: &NifFile) -> bool {
    nif.blocks.iter().any(|block| {
        field_ref(block, "Collision Object")
            .filter(|id| *id >= 0)
            .and_then(|id| nif.get_block(id as usize))
            .is_some_and(|collision| is_collision_object_type(&collision.type_name))
    })
}

fn is_collision_object_type(type_name: &str) -> bool {
    matches!(type_name, "bhkCollisionObject" | "bhkNPCollisionObject")
}

fn scene_root_id(nif: &NifFile, node_id: usize) -> usize {
    let mut current = node_id;
    let mut seen = HashSet::new();
    while seen.insert(current) {
        let Some(parent) = find_parent_node_id(nif, current) else {
            return current;
        };
        current = parent;
    }
    0
}

fn find_parent_node_id(nif: &NifFile, child_id: usize) -> Option<usize> {
    for block in nif.blocks.iter() {
        if !is_node_type(&block.type_name) {
            continue;
        }
        if ref_array(block.get_field("Children"))
            .iter()
            .any(|id| *id == child_id as i32)
        {
            return Some(block.block_id);
        }
    }
    None
}

fn normalize_fo4_root_node(
    nif: &mut NifFile,
    weapon_role: Option<&str>,
    normalize_fo76_static_flags: bool,
    preserve_fo76_static_root_flag: bool,
    report: &mut ConvertFileReport,
) {
    let mut roots: Vec<usize> = nif
        .header
        .footer_roots
        .iter()
        .filter_map(|id| (*id >= 0).then_some(*id as usize))
        .collect();
    if roots.is_empty() && !nif.blocks.is_empty() {
        roots.push(0);
    }
    let melee_root = matches!(weapon_role, Some("melee"))
        .then(|| roots.first().copied())
        .flatten();
    let mut converted = 0usize;
    for root_id in roots {
        let root_controller_is_manager = nif
            .blocks
            .get(root_id)
            .and_then(|root| root.get_field("Controller"))
            .map(NifValue::as_i64)
            .and_then(|controller| (controller >= 0).then_some(controller as usize))
            .and_then(|controller_id| nif.blocks.get(controller_id))
            .is_some_and(|controller| controller.type_name == "NiControllerManager");
        {
            let Some(root) = nif.blocks.get_mut(root_id) else {
                continue;
            };
            if root.type_name == "BSFadeNode" {
                root.type_name = "NiNode".to_string();
                converted += 1;
                if let Some(flags) = value_u64(root.get_field("Flags"))
                    && flags & NIF_NODE_PRESERVE_HIGH_FLAG_COMPANION != 0
                    && flags & NIF_NODE_EDITOR_MARKER_FLAG == 0
                {
                    root.set_field(
                        "Flags",
                        NifValue::UInt(flags & !NIF_NODE_PRESERVE_HIGH_FLAG_COMPANION),
                    );
                    converted += 1;
                }
            }
            if root_controller_is_manager
                && root.type_name == "NiNode"
                && value_u64(root.get_field("Flags")).is_some_and(|flags| {
                    flags != FO4_NINODE_ROOT_FLAGS && (flags & !FO4_NINODE_ROOT_FLAGS) != 0
                })
            {
                root.set_field("Flags", NifValue::UInt(FO4_NINODE_ROOT_FLAGS));
                converted += 1;
            } else if normalize_fo76_static_flags
                && !preserve_fo76_static_root_flag
                && root.type_name == "NiNode"
                && value_u64(root.get_field("Flags"))
                    .is_some_and(|flags| flags & FO76_STATIC_ROOT_FLAG != 0)
            {
                let flags = value_u64(root.get_field("Flags")).unwrap_or_default();
                root.set_field("Flags", NifValue::UInt(flags & !FO76_STATIC_ROOT_FLAG));
                converted += 1;
            }
            if root.get_field("Collision Object").is_none() {
                root.set_field("Collision Object", NifValue::Ref(-1));
                converted += 1;
            }
            if root.get_field("Children").is_none() {
                root.set_field("Children", NifValue::Array(Vec::new()));
                converted += 1;
            }
            let child_count = match root.get_field("Children") {
                Some(NifValue::Array(children)) => children.len() as u64,
                _ => 0,
            };
            if root.get_field("Num Children").map(NifValue::as_i64) != Some(child_count as i64) {
                root.set_field("Num Children", NifValue::UInt(child_count));
                converted += 1;
            }
            if matches!(weapon_role, Some("gun")) {
                let name = string_field(root, "Name").unwrap_or_default();
                if name != "Weapon" {
                    root.set_field("Name", NifValue::String("Weapon".to_string()));
                    converted += 1;
                }
            }
        }
    }
    if let Some(root_id) = melee_root
        && ensure_root_weapon_marker(nif, root_id)
    {
        converted += 1;
    }
    if converted > 0 {
        nif.rebuild_header();
        report
            .changes
            .push(format!("Normalized FO4 root data: {converted} change(s)"));
    }
}

fn is_scol_aggregate_nif(path: &Path, nif: &NifFile) -> bool {
    if path.components().any(|component| {
        component
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case("scol")
    }) {
        return true;
    }

    nif.blocks.first().is_some_and(|root| {
        let name = string_field(root, "Name")
            .unwrap_or_default()
            .to_ascii_lowercase();
        name.ends_with("_scol") || name.contains("statcoll")
    })
}

fn normalize_fo76_fo4_scene_node_flags(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut normalized = 0usize;
    for block in nif.blocks.iter_mut() {
        if !is_node_type(&block.type_name) {
            continue;
        }
        let Some(flags) = value_u64(block.get_field("Flags")) else {
            continue;
        };
        if flags & NIF_NODE_EDITOR_MARKER_FLAG == 0 {
            continue;
        }
        if string_field(block, "Name").as_deref() == Some("EditorMarker") {
            continue;
        }
        if flags & NIF_NODE_PRESERVE_HIGH_FLAG_COMPANION != 0 {
            continue;
        }
        block.set_field(
            "Flags",
            NifValue::UInt(flags & !NIF_NODE_EDITOR_MARKER_FLAG),
        );
        normalized += 1;
    }
    if normalized > 0 {
        report.changes.push(format!(
            "Normalized FO76 scene node flags for FO4 on {normalized} node(s)"
        ));
    }
}

fn normalize_legacy_fo4_av_flags(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut normalized = 0usize;
    for block in &mut nif.blocks {
        if !crate::schema::SCHEMA.is_subtype_of(&block.type_name, "NiAVObject") {
            continue;
        }
        let Some(flags) = value_u64(block.get_field("Flags")) else {
            continue;
        };
        if flags & NIF_NODE_PRESERVE_HIGH_FLAG_COMPANION == 0 {
            continue;
        }
        block.set_field(
            "Flags",
            NifValue::UInt(flags & !NIF_NODE_PRESERVE_HIGH_FLAG_COMPANION),
        );
        normalized += 1;
    }
    if normalized > 0 {
        report.changes.push(format!(
            "Removed pre-FO4 0x80000 flag from {normalized} AV object(s)"
        ));
    }
}

fn ensure_root_weapon_marker(nif: &mut NifFile, root_id: usize) -> bool {
    let original_extra_ids = nif
        .get_block(root_id)
        .and_then(|root| root.get_field("Extra Data List"))
        .map(|value| ref_array(Some(value)))
        .unwrap_or_default();
    let candidate_ids = original_extra_ids
        .iter()
        .filter_map(|id| usize::try_from(*id).ok())
        .filter(|id| nif.get_block(*id).is_some_and(is_weapon_marker_candidate))
        .collect::<Vec<_>>();
    let marker_id = candidate_ids
        .iter()
        .copied()
        .find(|id| extra_data_parent_ids(nif, *id) == [root_id])
        .unwrap_or_else(|| nif.add_block("NiStringExtraData", None));
    let mut changed = candidate_ids.as_slice() != [marker_id];
    if let Some(marker) = nif.blocks.get_mut(marker_id) {
        if string_field(marker, "Name").unwrap_or_default() != "Prn" {
            marker.set_field("Name", NifValue::String("Prn".to_string()));
            changed = true;
        }
        if string_field(marker, "String Data").unwrap_or_default() != "WEAPON" {
            marker.set_field("String Data", NifValue::String("WEAPON".to_string()));
            changed = true;
        }
    }

    let candidate_set = candidate_ids.into_iter().collect::<HashSet<_>>();
    let mut extra_ids = Vec::with_capacity(original_extra_ids.len() + 1);
    for extra_id in original_extra_ids.iter().copied() {
        let Some(id) = usize::try_from(extra_id).ok() else {
            continue;
        };
        if candidate_set.contains(&id) {
            if id == marker_id && !extra_ids.contains(&extra_id) {
                extra_ids.push(extra_id);
            }
        } else if !extra_ids.contains(&extra_id) {
            extra_ids.push(extra_id);
        }
    }
    if !extra_ids.contains(&(marker_id as i32)) {
        extra_ids.push(marker_id as i32);
    }
    changed |= original_extra_ids != extra_ids;
    if let Some(root) = nif.blocks.get_mut(root_id) {
        root.set_field(
            "Extra Data List",
            NifValue::Array(extra_ids.iter().copied().map(NifValue::Ref).collect()),
        );
        root.set_field(
            "Num Extra Data List",
            NifValue::UInt(extra_ids.len() as u64),
        );
    }
    changed
}

fn is_weapon_marker_candidate(block: &NifBlock) -> bool {
    block.type_name == "NiStringExtraData"
        && matches!(
            string_field(block, "Name")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "prn" | "weapon"
        )
}

fn extra_data_parent_ids(nif: &NifFile, extra_id: usize) -> Vec<usize> {
    nif.blocks
        .iter()
        .filter(|block| {
            block
                .get_field("Extra Data List")
                .map(|value| ref_array(Some(value)))
                .is_some_and(|ids| ids.contains(&(extra_id as i32)))
        })
        .map(|block| block.block_id)
        .collect()
}

fn required_legacy_glow_texture_paths(
    nif: &NifFile,
    source_game: &str,
    target_game: &str,
) -> HashSet<String> {
    if !matches!(source_game, "fnv" | "fo3") || target_game != "fo4" {
        return HashSet::new();
    }
    nif.blocks
        .iter()
        .filter(|shader| shader.type_name == "BSShaderPPLightingProperty")
        .filter(|shader| {
            value_u64(shader.get_field("Shader Type")) == Some(BSLSP_SHADER_TYPE_GLOW)
                || string_field(shader, "Shader Type")
                    .is_some_and(|value| value.to_ascii_lowercase().contains("glow"))
                || flag_names_to_bits(shader.get_field("Shader Flags 2"), false) & SLSF2_GLOW_MAP
                    != 0
        })
        .filter_map(|shader| field_ref(shader, "Texture Set"))
        .filter(|id| *id >= 0)
        .filter_map(|id| nif.get_block(id as usize))
        .filter_map(|texture_set| {
            value_array(texture_set.get_field("Textures"))
                .get(2)
                .cloned()
        })
        .filter_map(|value| match value {
            NifValue::String(path) if !path.trim_end_matches('\0').trim().is_empty() => {
                Some(canonical_texture_path(&path, "", "").to_ascii_lowercase())
            }
            _ => None,
        })
        .collect()
}

fn close_legacy_melee_texture_gaps(
    nif: &mut NifFile,
    source_nif: &Path,
    target_nif: &Path,
    bgsm_output_dir: Option<&Path>,
    required_glow_textures: &HashSet<String>,
    report: &mut ConvertFileReport,
) -> Result<Vec<PlannedTextureEmission>, std::io::Error> {
    let Some(source_data_root) = asset_data_root(source_nif, "meshes") else {
        report.warnings.push(format!(
            "Legacy melee textures: could not locate source Data root for {}",
            source_nif.display()
        ));
        return Ok(Vec::new());
    };
    let target_data_root = bgsm_output_dir
        .and_then(|path| asset_data_root(path, "materials"))
        .or_else(|| asset_data_root(target_nif, "meshes"));
    let mut cleared_glow_texture_sets = HashSet::new();
    let mut emissions = Vec::new();
    let mut planned_targets = HashSet::new();

    for texture_set in nif
        .blocks
        .iter_mut()
        .filter(|block| block.type_name == "BSShaderTextureSet")
    {
        let mut textures = value_array(texture_set.get_field("Textures"));
        textures.resize(FO4_TEXTURE_SLOT_COUNT, NifValue::String(String::new()));
        let mut changed = false;

        if let Some(NifValue::String(glow_path)) = textures.get(2) {
            let source_key = canonical_texture_path(glow_path, "", "");
            let source_path = asset_path(&source_data_root, &source_key);
            if source_key.to_ascii_lowercase().ends_with("_g.dds")
                && source_path.as_ref().is_some_and(|path| !source_vfs::is_file(&path))
                && !required_glow_textures.contains(&source_key.to_ascii_lowercase())
            {
                textures[2] = NifValue::String(String::new());
                cleared_glow_texture_sets.insert(texture_set.block_id);
                changed = true;
                report.changes.push(format!(
                    "Legacy melee textures: cleared optional missing glow {source_key}"
                ));
            }
        }

        if let Some(NifValue::String(normal_path)) = textures.get(1) {
            let source_key = canonical_texture_path(normal_path, "", "");
            let source_path = asset_path(&source_data_root, &source_key);
            if source_key.to_ascii_lowercase().ends_with("_n.dds")
                && source_path.as_ref().is_some_and(|path| !source_vfs::is_file(&path))
            {
                let Some(target_data_root) = target_data_root.as_ref() else {
                    report.warnings.push(format!(
                        "Legacy melee textures: cannot emit missing normal fallback without a target Data root: {normal_path}"
                    ));
                    continue;
                };
                let Some(target_path) = asset_path(target_data_root, normal_path) else {
                    report.warnings.push(format!(
                        "Legacy melee textures: rejected unsafe target normal path {normal_path}"
                    ));
                    continue;
                };
                if source_vfs::exists(&target_path) && !source_vfs::is_file(&target_path) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "legacy melee normal target is not a file: {}",
                            target_path.display()
                        ),
                    ));
                }
                if !source_vfs::is_file(&target_path) && planned_targets.insert(target_path.clone()) {
                    emissions.push(PlannedTextureEmission {
                        target_path,
                        target_relative_path: normal_path.clone(),
                        bytes: flat_fo4_normal_dds,
                    });
                }
            }
        }

        if changed {
            texture_set.set_field("Textures", NifValue::Array(textures));
        }
    }

    if !cleared_glow_texture_sets.is_empty() {
        for shader in nif
            .blocks
            .iter_mut()
            .filter(|block| block.type_name == "BSLightingShaderProperty")
        {
            let Some(texture_set_id) = field_ref(shader, "Texture Set").filter(|id| *id >= 0)
            else {
                continue;
            };
            if !cleared_glow_texture_sets.contains(&(texture_set_id as usize)) {
                continue;
            }
            clear_shader_flag(shader, "Shader Flags 2", SLSF2_GLOW_MAP);
            clear_shader_flag(shader, "Shader Flags 2:FO4", SLSF2_GLOW_MAP);
            if value_u64(shader.get_field("Shader Type")) == Some(BSLSP_SHADER_TYPE_GLOW) {
                shader.set_field("Shader Type", NifValue::UInt(BSLSP_SHADER_TYPE_DEFAULT));
            }
        }
    }

    Ok(emissions)
}

fn asset_data_root(path: &Path, asset_directory: &str) -> Option<PathBuf> {
    path.ancestors()
        .find(|ancestor| {
            ancestor
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(asset_directory))
        })
        .and_then(Path::parent)
        .map(Path::to_path_buf)
}

fn asset_path(data_root: &Path, asset_path: &str) -> Option<PathBuf> {
    let normalized = asset_path.trim_end_matches('\0').trim().replace('/', "\\");
    if normalized.is_empty()
        || Path::new(&normalized).is_absolute()
        || normalized
            .split('\\')
            .any(|component| component.is_empty() || component == ".." || component == ".")
    {
        return None;
    }
    let mut parts = normalized.split('\\');
    let root = parts.next()?;
    if !matches!(
        root.to_ascii_lowercase().as_str(),
        "textures" | "materials" | "meshes"
    ) {
        return None;
    }
    let mut output = data_root.join(root);
    for part in parts {
        output.push(part);
    }
    Some(output)
}

fn emit_planned_textures(
    emissions: &[PlannedTextureEmission],
    report: &mut ConvertFileReport,
) -> Result<(), std::io::Error> {
    static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for emission in emissions {
        let bytes = (emission.bytes)();
        if let Some(parent) = emission.target_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let sequence = TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let extension = emission
            .target_path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("dds");
        let temporary = emission.target_path.with_extension(format!(
            "{extension}.tmp.{}.{}",
            std::process::id(),
            sequence
        ));
        let write_result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            use std::io::Write;
            file.write_all(&bytes)?;
            file.sync_all()
        })();
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        if let Err(error) = std::fs::hard_link(&temporary, &emission.target_path) {
            let _ = std::fs::remove_file(&temporary);
            if !source_vfs::is_file(&emission.target_path) {
                return Err(error);
            }
        } else {
            std::fs::remove_file(&temporary)?;
        }
        report.changes.push(format!(
            "Legacy textures: emitted deterministic {}",
            emission.target_relative_path
        ));
        report
            .emitted_textures
            .push(emission.target_path.to_string_lossy().into_owned());
    }
    Ok(())
}

pub fn flat_fo4_normal_dds() -> Vec<u8> {
    fn push_u32(bytes: &mut Vec<u8>, value: u32) {
        bytes.extend_from_slice(&value.to_le_bytes());
    }

    let mut bytes = Vec::with_capacity(176);
    bytes.extend_from_slice(b"DDS ");
    push_u32(&mut bytes, 124);
    push_u32(&mut bytes, 0x000a_1007);
    push_u32(&mut bytes, 4);
    push_u32(&mut bytes, 4);
    push_u32(&mut bytes, 16);
    push_u32(&mut bytes, 0);
    push_u32(&mut bytes, 3);
    for _ in 0..11 {
        push_u32(&mut bytes, 0);
    }
    push_u32(&mut bytes, 32);
    push_u32(&mut bytes, 0x0000_0004);
    bytes.extend_from_slice(b"ATI2");
    for _ in 0..5 {
        push_u32(&mut bytes, 0);
    }
    push_u32(&mut bytes, 0x0040_1008);
    for _ in 0..4 {
        push_u32(&mut bytes, 0);
    }
    let flat_channel = [128, 128, 0, 0, 0, 0, 0, 0];
    for _ in 0..3 {
        bytes.extend_from_slice(&flat_channel);
        bytes.extend_from_slice(&flat_channel);
    }
    bytes
}

fn normalize_texture_sets(
    nif: &mut NifFile,
    source_game: &str,
    target_game: &str,
    texture_namespace: Option<&str>,
    texture_namespace_paths: &HashSet<String>,
    report: &mut ConvertFileReport,
) {
    let mut normalized = 0usize;
    let mut invalid = 0usize;
    for block in nif.blocks.iter_mut() {
        if block.type_name != "BSShaderTextureSet" {
            continue;
        }
        let mut textures = value_array(block.get_field("Textures"));
        textures.resize(FO4_TEXTURE_SLOT_COUNT, NifValue::String(String::new()));
        textures.truncate(FO4_TEXTURE_SLOT_COUNT);
        let mut changed = false;
        for texture in textures.iter_mut() {
            let NifValue::String(path) = texture else {
                continue;
            };
            if path.trim_end_matches('\0').trim().is_empty() {
                if !path.is_empty() {
                    *path = String::new();
                    changed = true;
                }
                continue;
            }
            if path.chars().any(char::is_control)
                || Path::new(path).is_absolute()
                || path.split(['/', '\\']).any(|component| component == "..")
                || !path
                    .trim_end_matches('\0')
                    .to_ascii_lowercase()
                    .ends_with(".dds")
            {
                *path = String::new();
                changed = true;
                invalid += 1;
                continue;
            }
            let source_key = canonical_texture_path(path, "", "");
            let mut updated = canonical_texture_path(path, source_game, target_game);
            updated = namespace_texture_set_path(
                &updated,
                texture_namespace,
                texture_namespace_paths,
                Some(&source_key),
            );
            if updated != *path {
                *path = updated;
                changed = true;
            }
        }
        block.set_field(
            "Num Textures",
            NifValue::UInt(FO4_TEXTURE_SLOT_COUNT as u64),
        );
        block.set_field("Textures", NifValue::Array(textures));
        if changed {
            normalized += 1;
        }
    }
    if normalized > 0 {
        report.changes.push(format!(
            "BSShaderTextureSet: normalized {normalized} block's texture paths"
        ));
    }
    if invalid > 0 {
        report.warnings.push(format!(
            "BSShaderTextureSet: cleared {invalid} invalid source texture path(s)"
        ));
    }
}

fn normalize_inline_texture_paths(nif: &mut NifFile, source_game: &str, options: &ConvertFileOptions, report: &mut ConvertFileReport) {
    let mut changed = 0usize;
    for block in &mut nif.blocks {
        if options.keep_fo76_materials && (block.type_name != "BSEffectShaderProperty" || is_shader_block_with_external_material(block)) {
            continue;
        }
        let fields: &[&str] = match block.type_name.as_str() {
            "BSEffectShaderProperty" => &[
                "Source Texture",
                "Grayscale Texture",
                "Greyscale Texture",
                "Env Map Texture",
                "Normal Texture",
                "Env Mask Texture",
            ],
            "BSSkyShaderProperty" => &["Source Texture"],
            "BSShaderNoLightingProperty" | "TallGrassShaderProperty" | "TileShaderProperty" => {
                &["File Name"]
            }
            _ => &[],
        };
        for field in fields {
            let Some(NifValue::String(path)) = block.get_field(field).cloned() else {
                continue;
            };
            if path.trim_end_matches('\0').trim().is_empty() {
                continue;
            }
            let canonical = canonical_texture_path(&path, "", "");
            // Relocation never takes FO4's shared cubemaps, so they keep their own path.
            let cubemap = canonical.to_ascii_lowercase().starts_with(r"textures\shared\cubemaps\");
            let normalized = if options.keep_fo76_materials {
                if cubemap {
                    continue;
                }
                let relocated = namespace_texture_set_path(&canonical, options.asset_prefix.as_deref(), &options.asset_namespace_paths, None);
                if relocated == canonical {
                    continue;
                }
                relocated
            } else {
                let fo4 = canonical_texture_path(&path, source_game, "fo4");
                if cubemap {
                    fo4
                } else {
                    // The texture phase writes relocated textures only under the namespace.
                    namespace_texture_set_path(&fo4, options.asset_prefix.as_deref(), &options.asset_namespace_paths, Some(&canonical))
                }
            };
            if normalized != path {
                block.set_field(field, NifValue::String(normalized));
                changed += 1;
            }
        }
    }
    if changed > 0 {
        report.changes.push(format!(
            "Inline shader textures: normalized {changed} {source_game} texture path(s) for FO4"
        ));
    }
}

fn normalize_external_material_names(
    nif: &mut NifFile,
    material_namespace: Option<&str>,
    material_namespace_paths: &HashSet<String>,
    report: &mut ConvertFileReport,
) {
    let mut normalized = 0usize;
    for block in nif.blocks.iter_mut() {
        if !is_shader_block_with_external_material(block) {
            continue;
        }
        let Some(name) = string_field(block, "Name") else {
            continue;
        };
        let mut updated = canonical_material_path(&name);
        updated = namespace_external_material_path(
            &updated,
            material_namespace,
            material_namespace_paths,
        );
        if updated == name {
            continue;
        }
        block.set_field("Name", NifValue::String(updated));
        normalized += 1;
    }
    if normalized > 0 {
        report.changes.push(format!(
            "Shader material paths: normalized {normalized} external material reference(s)"
        ));
    }
}

fn namespace_external_material_path(
    path: &str,
    material_namespace: Option<&str>,
    material_namespace_paths: &HashSet<String>,
) -> String {
    let Some(namespace) = material_namespace
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return path.to_owned();
    };
    let canonical = canonical_material_path(path);
    let lower = canonical.to_ascii_lowercase();
    if lower == FO4_DIRT_PATH_MATERIAL.to_ascii_lowercase()
        || lower.starts_with("materials\\template\\")
    {
        return canonical;
    }

    let namespace = namespace.trim_matches(|c| c == '/' || c == '\\');
    if namespace.is_empty() {
        return canonical;
    }
    if !material_namespace_paths.is_empty()
        && !material_namespace_paths.contains(&namespace_match_key(&canonical, namespace))
    {
        return canonical;
    }
    let mut parts: Vec<&str> = canonical
        .split('\\')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() < 2 || !parts[0].eq_ignore_ascii_case("materials") {
        return canonical;
    }
    if parts[1].eq_ignore_ascii_case(namespace) {
        parts[0] = "Materials";
        parts[1] = namespace;
        return parts.join("\\");
    }
    parts.insert(1, namespace);
    parts[0] = "Materials";
    parts.join("\\")
}

fn namespace_texture_set_path(
    path: &str,
    texture_namespace: Option<&str>,
    texture_namespace_paths: &HashSet<String>,
    source_path: Option<&str>,
) -> String {
    if path.trim_end_matches('\0').trim().is_empty() {
        return String::new();
    }
    let Some(namespace) = texture_namespace
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return path.to_owned();
    };
    let canonical = canonical_texture_path(path, "", "");
    let namespace = namespace.trim_matches(|c| c == '/' || c == '\\');
    if namespace.is_empty() {
        return canonical;
    }
    if !texture_namespace_paths.is_empty() {
        let output_key = namespace_match_key(&canonical, namespace);
        let source_key = source_path.map(|path| namespace_match_key(path, namespace));
        if !texture_namespace_paths.contains(&output_key)
            && !source_key
                .as_ref()
                .is_some_and(|key| texture_namespace_paths.contains(key))
        {
            return canonical;
        }
    }
    let mut parts: Vec<&str> = canonical
        .split('\\')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() < 2 || !parts[0].eq_ignore_ascii_case("textures") {
        return canonical;
    }
    if parts[1].eq_ignore_ascii_case(namespace) {
        parts[0] = "textures";
        parts[1] = namespace;
        return parts.join("\\");
    }
    parts.insert(1, namespace);
    parts[0] = "textures";
    parts.join("\\")
}

fn namespace_match_key(path: &str, namespace: &str) -> String {
    let mut parts: Vec<String> = path
        .replace('\\', "/")
        .split('/')
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase())
        .collect();
    if parts.len() >= 2 && parts[1].eq_ignore_ascii_case(namespace) {
        parts.remove(1);
    }
    parts.join("/")
}

fn is_shader_block_with_external_material(block: &NifBlock) -> bool {
    if !matches!(
        block.type_name.as_str(),
        "BSLightingShaderProperty" | "BSEffectShaderProperty"
    ) {
        return false;
    }
    let Some(name) = string_field(block, "Name") else {
        return false;
    };
    let lower = name.trim_end_matches('\0').trim().to_ascii_lowercase();
    lower.ends_with(".bgsm") || lower.ends_with(".bgem")
}

fn canonical_material_path(path: &str) -> String {
    canonical_asset_path(path, "materials", "Materials")
}

fn canonical_texture_path(path: &str, source_game: &str, target_game: &str) -> String {
    let mut normalized = path.trim_end_matches('\0').trim().replace('/', "\\");
    if source_game == "fo76" && target_game == "fo4" {
        normalized = rewrite_fo76_texture_path_to_fo4(&normalized).replace('/', "\\");
    }
    canonical_asset_path(&normalized, "textures", "textures")
}

fn canonical_asset_path(path: &str, root: &str, canonical_root: &str) -> String {
    let mut normalized = path.trim_end_matches('\0').trim().replace('/', "\\");
    while normalized.contains("\\\\") {
        normalized = normalized.replace("\\\\", "\\");
    }
    let parts_without_empty: Vec<&str> = normalized
        .split('\\')
        .filter(|part| !part.is_empty())
        .collect();
    if let Some(root_index) = parts_without_empty
        .iter()
        .rposition(|part| part.eq_ignore_ascii_case(root))
    {
        let mut rooted_parts = parts_without_empty[root_index..].to_vec();
        rooted_parts[0] = canonical_root;
        normalized = rooted_parts.join("\\");
    }
    let root_prefix = format!("{canonical_root}\\");
    if !normalized
        .to_ascii_lowercase()
        .starts_with(&root_prefix.to_ascii_lowercase())
    {
        normalized = format!("{canonical_root}\\{}", normalized.trim_start_matches('\\'));
    }
    let mut parts: Vec<&str> = normalized.split('\\').collect();
    if parts.len() > 1 && mk_core::asset_path::is_known_asset_prefix(parts[1]) {
        parts.remove(1);
    }
    parts.join("\\")
}

fn rewrite_fo76_texture_path_to_fo4(path: &str) -> String {
    let clean = path.trim_end_matches('\0');
    if clean.is_empty() {
        return path.to_owned();
    }
    let normalized = clean.replace('\\', "/");
    let (dir, basename) = normalized
        .rsplit_once('/')
        .map(|(dir, basename)| (format!("{dir}/"), basename))
        .unwrap_or_else(|| (String::new(), normalized.as_str()));
    if let Some(updated) = rename_fo76_character_eye_texture_to_fo4(&dir, basename) {
        return format!("{dir}{updated}");
    }
    match rename_fo76_texture_basename_to_fo4(basename) {
        Some(updated) => format!("{dir}{updated}"),
        None => normalized,
    }
}

fn rename_fo76_character_eye_texture_to_fo4(dir: &str, basename: &str) -> Option<String> {
    if !dir
        .trim_matches('/')
        .eq_ignore_ascii_case("actors/character/eyes")
    {
        return None;
    }
    let (stem, ext) = basename
        .rfind('.')
        .map(|dot| (&basename[..dot], &basename[dot..]))
        .unwrap_or((basename, ""));
    match stem.to_ascii_lowercase().as_str() {
        // The _d diffuse carries FO76's lash-strand alpha where the FO76 lash geometry UVs sample; FO4's vanilla EyeBrown.dds has
        // a different layout there, so it must stay on the shipped FO76 texture. Bare iris diffuses map to the vanilla texture.
        "eyebro_d" | "eyebrown_d" => Some(format!("eyebrown_d{ext}")),
        "eyebro" | "eyebrown" => Some(format!("EyeBrown{ext}")),
        "eyebro_n" | "eyebrown_n" => Some(format!("EyeBrown_n{ext}")),
        "eyebro_r" | "eyebro_s" | "eyebrown_r" | "eyebrown_s" => Some(format!("Eye_s{ext}")),
        "eyebro_l" | "eyebro_g" | "eyebrown_l" | "eyebrown_g" => Some(format!("EyeBrown_sk{ext}")),
        "eyebrownbloodshot" => Some(format!("EyeBrownBloodshot{ext}")),
        _ => None,
    }
}

fn rename_fo76_texture_basename_to_fo4(basename: &str) -> Option<String> {
    let (stem, ext) = basename
        .rfind('.')
        .map(|dot| (&basename[..dot], &basename[dot..]))
        .unwrap_or((basename, ""));
    let lower = stem.to_ascii_lowercase();
    if lower.ends_with("_r") {
        return Some(format!("{}_s{}", &stem[..stem.len() - 2], ext));
    }
    if lower.ends_with("_l") {
        return Some(format!("{}_g{}", &stem[..stem.len() - 2], ext));
    }
    None
}

pub(crate) fn remove_blocks(nif: &mut NifFile, remove: HashSet<usize>) {
    if remove.is_empty() {
        return;
    }
    let mut ids: Vec<usize> = remove.into_iter().collect();
    ids.sort_unstable();
    let lightning_refs = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSProceduralLightningController")
        .map(|block| {
            let refs = (1..=9)
                .filter_map(|index| {
                    let field = format!("Interpolator {index}");
                    field_ref(block, &field).map(|reference| (field, reference))
                })
                .collect::<Vec<_>>();
            (block.block_id, refs)
        })
        .collect::<Vec<_>>();
    let old_len = nif.blocks.len();
    let removed = ids.iter().copied().collect::<HashSet<_>>();
    let remap = (0..old_len)
        .map(|old_id| {
            let new_id = if removed.contains(&old_id) {
                -1
            } else {
                (old_id - ids.partition_point(|removed_id| *removed_id < old_id)) as i32
            };
            (old_id as i32, new_id)
        })
        .collect::<HashMap<_, _>>();
    nif.remove_blocks(&ids);
    for (old_controller, refs) in lightning_refs {
        let Some(new_controller) = remap
            .get(&(old_controller as i32))
            .copied()
            .filter(|controller| *controller >= 0)
            .map(|controller| controller as usize)
        else {
            continue;
        };
        let Some(block) = nif.blocks.get_mut(new_controller) else {
            continue;
        };
        for (field, old_reference) in refs {
            let new_reference = if old_reference < 0 {
                old_reference
            } else {
                remap.get(&old_reference).copied().unwrap_or(-1)
            };
            block.set_field(&field, NifValue::Ref(new_reference));
        }
    }
}

#[cfg(test)]
fn replace_block_ref(nif: &mut NifFile, old_ref: i32, new_ref: i32) {
    for block in nif.blocks.iter_mut() {
        for value in block.fields.values_mut() {
            replace_value_ref(value, old_ref, new_ref);
        }
        if block.type_name == "NiDefaultAVObjectPalette"
            && let Some(NifValue::Array(entries)) = block.get_field("Objs").cloned()
        {
            let entries = entries
                .into_iter()
                .map(|entry| match entry {
                    NifValue::Struct(mut fields)
                        if value_ref(fields.get("AV Object")) == Some(old_ref) =>
                    {
                        fields.insert("AV Object".to_string(), NifValue::Ref(new_ref));
                        NifValue::Struct(fields)
                    }
                    entry => entry,
                })
                .collect();
            block.set_field("Objs", NifValue::Array(entries));
        }
    }
}

/// Points every reference to a key of `replaced` at its value, in one walk of the model. No new id
/// may be one of the old ones.
fn replace_block_refs(nif: &mut NifFile, replaced: &HashMap<i32, i32>) {
    if replaced.is_empty() {
        return;
    }
    fn replace(value: &mut NifValue, replaced: &HashMap<i32, i32>) {
        match value {
            NifValue::Ref(reference) => {
                if let Some(new_ref) = replaced.get(reference) {
                    *reference = *new_ref;
                }
            }
            NifValue::Array(values) => values.iter_mut().for_each(|value| replace(value, replaced)),
            NifValue::Struct(fields) => fields.values_mut().for_each(|value| replace(value, replaced)),
            _ => {}
        }
    }
    for block in nif.blocks.iter_mut() {
        for value in block.fields.values_mut() {
            replace(value, replaced);
        }
        // An `AV Object` the reader left as a number is not a `Ref` the walk above sees.
        if block.type_name == "NiDefaultAVObjectPalette"
            && let Some(NifValue::Array(entries)) = block.get_field_mut("Objs")
        {
            for entry in entries {
                if let NifValue::Struct(fields) = entry
                    && let Some(new_ref) = value_ref(fields.get("AV Object")).and_then(|old_ref| replaced.get(&old_ref))
                {
                    fields.insert("AV Object".to_string(), NifValue::Ref(*new_ref));
                }
            }
        }
    }
}

#[cfg(test)]
fn replace_value_ref(value: &mut NifValue, old_ref: i32, new_ref: i32) {
    match value {
        NifValue::Ref(reference) if *reference == old_ref => *reference = new_ref,
        NifValue::Array(values) => {
            for value in values {
                replace_value_ref(value, old_ref, new_ref);
            }
        }
        NifValue::Struct(fields) => {
            for value in fields.values_mut() {
                replace_value_ref(value, old_ref, new_ref);
            }
        }
        _ => {}
    }
}

/// FNV/FO3 animate glow and fade on the shape's NiMaterialProperty, which FO4 folds into the shader, so those controllers
/// become FO4 shader controllers on the shape's shader: sequence-driven ones in vanilla's controlled-block layout, and
/// free-running ones. Specular, ambient and diffuse colour animation has no FO4 channel the shader reads, so it is dropped.
fn convert_legacy_material_controllers(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut shader_by_shape: HashMap<String, usize> = HashMap::new();
    for block in &nif.blocks {
        if matches!(
            block.type_name.as_str(),
            "BSTriShape" | "BSSubIndexTriShape" | "NiParticleSystem" | "NiMeshParticleSystem" | "BSStripParticleSystem"
        )
            && let Some(name) = string_field(block, "Name")
            && let Some(shader) = field_ref(block, "Shader Property").filter(|id| *id >= 0)
        {
            shader_by_shape.entry(name).or_insert(shader as usize);
        }
    }
    // controller -> (shader, FO4 type, field, controlled value); BTreeMap keeps the chain order stable.
    let mut converted: BTreeMap<usize, (usize, &str, &str, u64)> = BTreeMap::new();
    let sequence_ids = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "NiControllerSequence")
        .map(|block| block.block_id)
        .collect::<Vec<_>>();
    for &sequence_id in &sequence_ids {
        let Some(NifValue::Array(mut controlled_blocks)) =
            nif.blocks[sequence_id].get_field("Controlled Blocks").cloned()
        else {
            continue;
        };
        let mut changed = false;
        for controlled_block in &mut controlled_blocks {
            let NifValue::Struct(fields) = controlled_block else {
                continue;
            };
            let texture_transform = match fields.get("Property Type").and_then(nif_value_string) {
                Some("NiMaterialProperty") => false,
                Some("NiTexturingProperty") => true,
                _ => continue,
            };
            let Some(&shader_id) = fields
                .get("Node Name")
                .and_then(nif_value_string)
                .and_then(|name| shader_by_shape.get(name))
            else {
                continue;
            };
            let Some(NifValue::Ref(controller_id)) = fields.get("Controller").cloned() else {
                continue;
            };
            let Some(shader_type) = nif.get_block(shader_id).map(|block| block.type_name.clone()) else {
                continue;
            };
            let effect = match shader_type.as_str() {
                "BSEffectShaderProperty" => true,
                "BSLightingShaderProperty" => false,
                _ => continue,
            };
            let Some(controller) = usize::try_from(controller_id).ok().and_then(|id| nif.get_block(id)) else {
                continue;
            };
            let mapped = if texture_transform {
                Some(controller)
                    .filter(|controller| controller.type_name == "NiTextureTransformController" && transforms_base_map(controller))
                    .and_then(|controller| fo4_uv_controller(controller, effect))
            } else {
                fo4_material_controller(
                    fields.get("Controller Type").and_then(nif_value_string).unwrap_or_default(),
                    fields.get("Controller ID").and_then(nif_value_string) == Some("SELF_ILLUM"),
                    effect,
                )
            };
            let Some((fo4_type, field, value)) = mapped else {
                continue;
            };
            fields.insert("Property Type".to_string(), NifValue::String(shader_type));
            fields.insert("Controller Type".to_string(), NifValue::String(fo4_type.to_string()));
            fields.insert("Controller ID".to_string(), NifValue::String(value.to_string()));
            converted
                .entry(controller_id as usize)
                .or_insert((shader_id, fo4_type, field, value));
            changed = true;
        }
        if changed {
            nif.blocks[sequence_id].set_field("Controlled Blocks", NifValue::Array(controlled_blocks));
        }
    }
    let sequence_driven = converted.len();
    // A texture transform a sequence plays but that has no FO4 mapping would loop forever once free-running; it is dropped.
    let sequence_controllers = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "NiControllerSequence")
        .flat_map(|sequence| value_array(sequence.get_field("Controlled Blocks")))
        .filter_map(|controlled| match controlled {
            NifValue::Struct(fields) => value_ref(fields.get("Controller")),
            _ => None,
        })
        .collect::<HashSet<_>>();
    for controller in &nif.blocks {
        if converted.contains_key(&controller.block_id) {
            continue;
        }
        let Some(&shader_id) = legacy_controller_shapes(controller)
            .first()
            .and_then(|name| shader_by_shape.get(name))
        else {
            continue;
        };
        let effect = match nif.get_block(shader_id).map(|block| block.type_name.as_str()) {
            Some("BSEffectShaderProperty") => true,
            Some("BSLightingShaderProperty") => false,
            _ => continue,
        };
        let self_illum = match controller.get_field("Target Color") {
            Some(NifValue::String(target)) => target == "TC_SELF_ILLUM",
            Some(target) => target.as_i64() == 3,
            None => false,
        };
        let mapped = if controller.type_name == "NiTextureTransformController" {
            fo4_uv_controller(controller, effect).filter(|_| !sequence_controllers.contains(&(controller.block_id as i32)))
        } else {
            fo4_material_controller(&controller.type_name, self_illum, effect)
        };
        if let Some((fo4_type, field, value)) = mapped {
            converted.insert(controller.block_id, (shader_id, fo4_type, field, value));
        }
    }
    if converted.is_empty() {
        return;
    }
    let shared_copies = copy_shared_material_controllers(nif, &shader_by_shape, &sequence_ids, &mut converted);

    let mut chains: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (&controller_id, &(shader_id, fo4_type, field, value)) in &converted {
        let controller = &mut nif.blocks[controller_id];
        controller.type_name = fo4_type.to_string();
        for legacy_field in ["Target Color", "Shader Map", "Texture Slot", "Operation"] {
            controller.fields.shift_remove(legacy_field);
        }
        controller.set_field("Target", NifValue::Ref(shader_id as i32));
        controller.set_field(field, NifValue::UInt(value));
        chains.entry(shader_id).or_default().push(controller_id);
    }
    // The writer takes block types from the header table. A stale one writes the FO4 layout under the legacy
    // type name and FO4 drops the whole model.
    nif.rebuild_header();
    for (shader_id, controllers) in chains {
        // The shader's own chain (refraction controllers, dropped later) follows ours, so detaching it
        // cannot cut ours off.
        let tail = field_ref(&nif.blocks[shader_id], "Controller")
            .filter(|id| *id >= 0 && !converted.contains_key(&(*id as usize)))
            .unwrap_or(-1);
        for pair in controllers.windows(2) {
            nif.blocks[pair[0]].set_field("Next Controller", NifValue::Ref(pair[1] as i32));
        }
        let last = *controllers.last().expect("chain has a controller");
        nif.blocks[last].set_field("Next Controller", NifValue::Ref(tail));
        nif.blocks[shader_id].set_field("Controller", NifValue::Ref(controllers[0] as i32));
    }
    let animated_emits = converted
        .values()
        .filter(|(_, fo4_type, _, value)| *fo4_type == "BSLightingShaderPropertyColorController" && *value == 1)
        .map(|(shader_id, ..)| *shader_id)
        .collect::<BTreeSet<_>>();
    let mut glow_masked = 0usize;
    for shader_id in animated_emits {
        if ensure_glow_map(nif, shader_id) && mask_animated_emit_by_glow_map(&mut nif.blocks[shader_id]) {
            glow_masked += 1;
        }
    }
    report.changes.push(format!(
        "Legacy material controllers -> FO4 shader controllers: {sequence_driven} sequence-driven + {} free-running ({shared_copies} copies for shapes sharing one); {glow_masked} animated emit(s) masked by their glow map",
        converted.len() - sequence_driven - shared_copies
    ));
}

/// FNV/FO3 shapes can share one animated property, so only the first gust moved; FO4 gives each shape its own shader, so
/// every other sharer gets its own controller and interpolator, and a sequence that plays the original plays the copies too.
fn copy_shared_material_controllers(
    nif: &mut NifFile,
    shader_by_shape: &HashMap<String, usize>,
    sequence_ids: &[usize],
    converted: &mut BTreeMap<usize, (usize, &'static str, &'static str, u64)>,
) -> usize {
    let originals = converted.iter().map(|(&id, &entry)| (id, entry)).collect::<Vec<_>>();
    let mut copies = Vec::new();
    for (controller_id, (shader_id, fo4_type, field, value)) in originals {
        // shortcut: emissive controllers stay on the first sharer, since FO4 lights a whole shape the emit reaches without a glow
        // mask; copy them once each sharer's masking is checked.
        let fade_or_scroll = match fo4_type {
            "BSEffectShaderPropertyFloatController" => (5..=9).contains(&value),
            "BSLightingShaderPropertyFloatController" => value == 12 || (20..=23).contains(&value),
            _ => false,
        };
        if !fade_or_scroll {
            continue;
        }
        let mut covered = HashSet::from([shader_id]);
        for shape in legacy_controller_shapes(&nif.blocks[controller_id]) {
            let Some(&other) = shader_by_shape.get(&shape) else { continue };
            if nif.blocks[other].type_name != nif.blocks[shader_id].type_name || !covered.insert(other) {
                continue;
            }
            let copy = clone_nif_block(nif, controller_id);
            if let Some(interpolator) = field_ref(&nif.blocks[copy], "Interpolator").filter(|id| *id >= 0) {
                let interpolator = clone_nif_block(nif, interpolator as usize);
                nif.blocks[copy].set_field("Interpolator", NifValue::Ref(interpolator as i32));
            }
            converted.insert(copy, (other, fo4_type, field, value));
            copies.push((controller_id as i32, copy, shape));
        }
    }
    if copies.is_empty() {
        return 0;
    }
    for &sequence_id in sequence_ids {
        let mut controlled_blocks = value_array(nif.blocks[sequence_id].get_field("Controlled Blocks"));
        let mut added = Vec::new();
        for controlled_block in &controlled_blocks {
            let NifValue::Struct(fields) = controlled_block else { continue };
            let controller = value_ref(fields.get("Controller"));
            for (_, copy, shape) in copies.iter().filter(|(original, ..)| Some(*original) == controller) {
                let mut fields = fields.clone();
                fields.insert("Node Name".to_string(), NifValue::String(shape.clone()));
                fields.insert("Controller".to_string(), NifValue::Ref(*copy as i32));
                if let Some(interpolator) = value_ref(fields.get("Interpolator")).filter(|id| *id >= 0) {
                    let interpolator = clone_nif_block(nif, interpolator as usize);
                    fields.insert("Interpolator".to_string(), NifValue::Ref(interpolator as i32));
                }
                added.push(NifValue::Struct(fields));
            }
        }
        if !added.is_empty() {
            controlled_blocks.extend(added);
            let count = controlled_blocks.len() as u64;
            nif.blocks[sequence_id].set_field("Controlled Blocks", NifValue::Array(controlled_blocks));
            nif.blocks[sequence_id].set_field("Num Controlled Blocks", NifValue::UInt(count));
        }
    }
    copies.len()
}

/// Without a glow map an FNV/FO3 emissive lights the shape through its diffuse. FO4 does not multiply the glow map by the
/// diffuse, so the diffuse is the glow map, as the game's own police cyberdog skull cap has it. Shapes that share the texture
/// set must not start to glow.
fn ensure_glow_map(nif: &mut NifFile, shader_id: usize) -> bool {
    let Some(set_id) = field_ref(&nif.blocks[shader_id], "Texture Set").filter(|id| *id >= 0) else {
        return false;
    };
    let mut textures = value_array(nif.get_block(set_id as usize).and_then(|set| set.get_field("Textures")));
    if textures.get(2).is_some_and(non_empty_texture) {
        return true;
    }
    if textures.len() < 3 || !non_empty_texture(&textures[0]) {
        return false;
    }
    textures[2] = textures[0].clone();
    let shared = nif.blocks.iter().filter(|block| field_ref(block, "Texture Set") == Some(set_id)).count() > 1;
    let own_set = if shared { clone_nif_block(nif, set_id as usize) } else { set_id as usize };
    nif.blocks[own_set].set_field("Textures", NifValue::Array(textures));
    nif.blocks[shader_id].set_field("Texture Set", NifValue::Ref(own_set as i32));
    true
}

/// FNV/FO3 mask a lit shape's emissive by its slot-2 glow map; FO4 reads that map only on the Glow type and loads the NIF
/// emissive only under Own_Emit. An emissive colour controller writes the emit regardless, so without both it lights the
/// whole shape. The glow technique outranks the reflection, as in `normalize_fo4_type_gated_shader_flags`, which ran earlier.
fn mask_animated_emit_by_glow_map(shader: &mut NifBlock) -> bool {
    if value_u64(shader.get_field("Shader Flags 1")).is_some_and(|flags| flags & SLSF1_OWN_EMIT != 0) {
        return false;
    }
    shader.set_field("Shader Type", NifValue::UInt(BSLSP_SHADER_TYPE_GLOW));
    for field in ["Shader Flags 1", "Shader Flags 1:FO4"] {
        set_shader_flag(shader, field, SLSF1_OWN_EMIT);
        clear_shader_flag(shader, field, SLSF1_ENVIRONMENT_MAPPING);
    }
    for field in ["Shader Flags 2", "Shader Flags 2:FO4"] {
        set_shader_flag(shader, field, SLSF2_GLOW_MAP);
    }
    for field in FO4_ENVIRONMENT_MAP_TYPE_FIELDS {
        shader.fields.shift_remove(field);
    }
    true
}

/// The FO4 UV controller for a base-map texture transform: `EffectShaderControlledVariable` U/V Offset 6/8, Scale 7/9,
/// `LightingShaderControlledFloat` 20-23. Rotation has none.
fn fo4_uv_controller(controller: &NifBlock, effect: bool) -> Option<(&'static str, &'static str, u64)> {
    let (effect_value, lighting_value) = match texture_transform_member(controller)? {
        0 => (6, 20),
        1 => (8, 22),
        3 => (7, 21),
        4 => (9, 23),
        _ => return None,
    };
    Some(if effect {
        ("BSEffectShaderPropertyFloatController", "Controlled Variable", effect_value)
    } else {
        ("BSLightingShaderPropertyFloatController", "Controlled Variable", lighting_value)
    })
}

fn fo4_material_controller(legacy_type: &str, self_illum: bool, effect: bool) -> Option<(&'static str, &'static str, u64)> {
    Some(match (legacy_type, self_illum, effect) {
        ("NiAlphaController", _, false) => ("BSLightingShaderPropertyFloatController", "Controlled Variable", 12),
        ("NiAlphaController", _, true) => ("BSEffectShaderPropertyFloatController", "Controlled Variable", 5),
        ("BSMaterialEmittanceMultController", _, false) => ("BSLightingShaderPropertyFloatController", "Controlled Variable", 11),
        ("BSMaterialEmittanceMultController", _, true) => ("BSEffectShaderPropertyFloatController", "Controlled Variable", 0),
        ("NiMaterialColorController", true, false) => ("BSLightingShaderPropertyColorController", "Controlled Color", 1),
        ("NiMaterialColorController", true, true) => ("BSEffectShaderPropertyColorController", "Controlled Color", 0),
        _ => return None,
    })
}

fn prune_legacy_material_controller_links(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut removed = 0usize;
    for sequence in nif
        .blocks
        .iter_mut()
        .filter(|block| block.type_name == "NiControllerSequence")
    {
        let Some(NifValue::Array(controlled_blocks)) =
            sequence.get_field("Controlled Blocks").cloned()
        else {
            continue;
        };
        let retained = controlled_blocks
            .into_iter()
            .filter(|controlled_block| {
                let NifValue::Struct(fields) = controlled_block else {
                    return true;
                };
                let property_type = fields
                    .get("Property Type")
                    .and_then(nif_value_string)
                    .unwrap_or_default();
                let controller_type = fields
                    .get("Controller Type")
                    .and_then(nif_value_string)
                    .unwrap_or_default();
                let incompatible =
                    matches!(property_type, "NiMaterialProperty" | "NiTexturingProperty")
                        || matches!(
                            controller_type,
                            "NiAlphaController"
                                | "NiMaterialColorController"
                                | "NiTextureTransformController"
                        );
                if incompatible {
                    removed += 1;
                }
                !incompatible
            })
            .collect::<Vec<_>>();
        sequence.set_field(
            "Num Controlled Blocks",
            NifValue::UInt(retained.len() as u64),
        );
        sequence.set_field("Controlled Blocks", NifValue::Array(retained));
    }
    if removed > 0 {
        report.changes.push(format!(
            "Legacy controllers: removed {removed} sequence link(s) targeting discarded material properties"
        ));
    }
}

fn nif_value_string(value: &NifValue) -> Option<&str> {
    match value {
        NifValue::String(value) => Some(value),
        _ => None,
    }
}

fn is_stray_legacy_root(type_name: &str) -> bool {
    type_name.ends_with("Property")
        || matches!(
            type_name,
            "NiSkinInstance" | "BSDismemberSkinInstance" | "NiSkinData" | "NiSkinPartition" | "NiTriShapeData" | "NiTriStripsData"
        )
}

fn prune_unreachable_legacy_blocks(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let mut reachable = HashSet::new();
    let mut pending = nif
        .header
        .footer_roots
        .iter()
        .copied()
        .filter(|root| *root >= 0)
        .map(|root| root as usize)
        // Some FNV meshes list stray shape data, skin and property blocks as extra roots; kept, a leftover BSDismemberSkinInstance
        // fails the whole file in FO4.
        .filter(|root| nif.blocks.get(*root).is_none_or(|block| !is_stray_legacy_root(&block.type_name)))
        .collect::<Vec<_>>();
    if pending.is_empty() && !nif.blocks.is_empty() {
        pending.push(0);
    }
    while let Some(block_id) = pending.pop() {
        if block_id >= nif.blocks.len() || !reachable.insert(block_id) {
            continue;
        }
        let mut references = Vec::new();
        let block = &nif.blocks[block_id];
        for (key, value) in &block.fields {
            if !crate::skin::first_person::is_stale_data_ref(block, key.as_str()) {
                collect_value_refs(value, &mut references);
            }
        }
        collect_legacy_nested_refs(block, &mut references);
        pending.extend(references);
    }

    let remove = nif
        .blocks
        .iter()
        .filter(|block| !reachable.contains(&block.block_id))
        .map(|block| block.block_id)
        .collect::<HashSet<_>>();
    if remove.is_empty() {
        return;
    }
    let removed = remove.len();
    remove_blocks(nif, remove);
    report.changes.push(format!(
        "Legacy cleanup: pruned {removed} unreachable property/controller block(s)"
    ));
}

fn detach_legacy_decal_placement_vector_nodes(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let decal_nodes = nif
        .blocks
        .iter()
        .filter(|block| {
            is_node_type(&block.type_name)
                && string_field(block, "Name")
                    .is_some_and(|name| name.starts_with("DecalPlacementVector"))
        })
        .map(|block| block.block_id as i32)
        .collect::<HashSet<_>>();
    if decal_nodes.is_empty() {
        return;
    }

    let mut detached = 0usize;
    for block in nif.blocks.iter_mut() {
        let Some(NifValue::Array(children)) = block.get_field("Children").cloned() else {
            continue;
        };
        let retained = children
            .into_iter()
            .filter(|child| {
                let remove = value_ref(Some(child)).is_some_and(|id| decal_nodes.contains(&id));
                detached += usize::from(remove);
                !remove
            })
            .collect::<Vec<_>>();
        block.set_field("Num Children", NifValue::UInt(retained.len() as u64));
        block.set_field("Children", NifValue::Array(retained));
    }
    if detached > 0 {
        report.changes.push(format!(
            "Legacy decals: detached {detached} placement-vector node reference(s)"
        ));
    }
}

/// Legacy Gamebryo block types the FO4 runtime has no RTTI entry for (measured absent from Fallout4.exe). They are detached
/// and then garbage-collected by [`prune_unreachable_legacy_blocks`]. A reviewed list, not everything [`is_fo4_block_type`]
/// rejects: stripping is destructive, so a list harvested from a binary must never drive it.
static LEGACY_BLOCK_TYPES_WITHOUT_FO4_EQUIVALENT: &[&str] = &[
    "BSRefractionFirePeriodController",
    "BSRefractionStrengthController",
    "NiBSBoneLODController",
    "NiGeomMorpherController",
    // Oblivion's two-set keyframe controller. Its only user, the unreferenced dev mesh creatures/minotaur/minotaurold.nif,
    // poses skeleton bones with zero-length single-key poses that are not the bind; creatures animate from their KF files.
    "BSKeyframeController",
    // Base-map translate/scale ones became FO4 shader UV controllers in
    // `convert_legacy_material_controllers`; rotation, other slots and sequence-played ones remain.
    "NiTextureTransformController",
    // Texture flipbooks: FO4 has no flip controller, so the base texture stays static.
    "NiFlipController",
    "bhkBlendController",
    // Fixed-function properties superseded by BSLightingShaderProperty, which `legacy_shader_to_lighting` has already synthesized.
    "Lighting30ShaderProperty",
    "NiSourceTexture",
    "NiStencilProperty",
    "NiTexturingProperty",
    // FO3/FNV decal placement; FO4 drives decals from the record side.
    "BSDecalPlacementVectorExtraData",
    // Legacy Havok that `regenerate_fo4_collision` does not handle. Phantoms are trigger volumes: rebuilding them as real FO4
    // collision would turn every trigger into an invisible wall, so they are dropped.
    "bhkAabbPhantom",
    "bhkBlendCollisionObject",
    "bhkBoxShape",
    "bhkCapsuleShape",
    "bhkConvexTransformShape",
    "bhkConvexVerticesShape",
    "bhkLimitedHingeConstraint",
    "bhkListShape",
    "bhkMalleableConstraint",
    "bhkMoppBvTreeShape",
    "bhkPCollisionObject",
    "bhkPackedNiTriStripsShape",
    "bhkRagdollConstraint",
    "bhkRigidBody",
    "bhkRigidBodyT",
    "bhkSPCollisionObject",
    "bhkSimpleShapePhantom",
    "bhkSphereShape",
    "bhkTransformShape",
    "hkPackedNiTriStripsData",
];

/// Ref-bearing arrays that carry a paired count field which must stay in sync.
const COUNTED_REF_ARRAYS: &[(&str, &str)] = &[
    ("Children", "Num Children"),
    ("Controlled Blocks", "Num Controlled Blocks"),
    ("Effects", "Num Effects"),
    ("Extra Data List", "Num Extra Data List"),
    ("Objs", "Num Objs"),
    ("Properties", "Num Properties"),
];

fn detach_legacy_blocks_without_fo4_equivalent(nif: &mut NifFile, report: &mut ConvertFileReport) {
    detach_blocks_where(
        nif,
        |block| LEGACY_BLOCK_TYPES_WITHOUT_FO4_EQUIVALENT.contains(&block.type_name.as_str()),
        report,
    );
}

/// Whatever legacy Havok/controller blocks the Skyrim bridges left (an unsupported shape, a constrained assembly) go on their
/// own with a per-file warning, so one untranslatable chain never fails the whole mesh.
fn drop_skyrim_blocks_without_fo4_equivalent(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let doomed = detach_blocks_where(
        nif,
        |block| LEGACY_BLOCK_TYPES_WITHOUT_FO4_EQUIVALENT.contains(&block.type_name.as_str()),
        report,
    );
    if doomed.is_empty() {
        return;
    }
    if let Some(change) = report.changes.last() {
        report.warnings.push(format!("Skyrim: {change}"));
    }
    remove_blocks(nif, doomed);
}

/// An `AuxBones\...` tail/aux-bone project: FO4 has none, so Skyrim conversion drops the graph block.
pub fn skyrim_behavior_graph_is_dropped(path: &str) -> bool {
    path.to_ascii_lowercase().replace('/', "\\").starts_with("auxbones\\")
}

/// Skyrim extra data FO4 cannot use: body/feet blood-decal placement (no FO4 block, so the block audit rejects the whole
/// mesh) and tail/aux-bone behavior graphs (`AuxBones\...`, which FO4 does not ship).
fn drop_skyrim_extra_data_without_fo4_equivalent(nif: &mut NifFile, report: &mut ConvertFileReport) {
    let doomed = detach_blocks_where(
        nif,
        |block| match block.type_name.as_str() {
            "BSDecalPlacementVectorExtraData" => true,
            "BSBehaviorGraphExtraData" => matches!(
                block.get_field("Behaviour Graph File"),
                Some(NifValue::String(path)) if skyrim_behavior_graph_is_dropped(path)
            ),
            _ => false,
        },
        report,
    );
    remove_blocks(nif, doomed);
}

fn detach_blocks_where(
    nif: &mut NifFile,
    doomed_block: impl Fn(&NifBlock) -> bool,
    report: &mut ConvertFileReport,
) -> HashSet<usize> {
    let doomed: HashSet<i32> = nif
        .blocks
        .iter()
        .filter(|block| doomed_block(block))
        .map(|block| block.block_id as i32)
        .collect();
    if doomed.is_empty() {
        return HashSet::new();
    }

    let mut dropped: BTreeMap<String, usize> = BTreeMap::new();
    for block in &nif.blocks {
        if doomed.contains(&(block.block_id as i32)) {
            *dropped.entry(block.type_name.clone()).or_default() += 1;
        }
    }

    for block in nif.blocks.iter_mut() {
        if doomed.contains(&(block.block_id as i32)) {
            continue;
        }
        for (array_field, count_field) in COUNTED_REF_ARRAYS {
            let Some(NifValue::Array(items)) = block.get_field(array_field).cloned() else {
                continue;
            };
            let original = items.len();
            // An entry goes if any ref inside it is doomed: a controlled block is a struct whose Interpolator / Controller refs are
            // what point at the dead controller.
            let retained: Vec<NifValue> = items
                .into_iter()
                .filter(|item| {
                    let mut refs = Vec::new();
                    collect_value_refs(item, &mut refs);
                    !refs.iter().any(|id| doomed.contains(&(*id as i32)))
                })
                .collect();
            if retained.len() == original {
                continue;
            }
            block.set_field(count_field, NifValue::UInt(retained.len() as u64));
            block.set_field(array_field, NifValue::Array(retained));
        }
        for value in block.fields.values_mut() {
            null_doomed_refs(value, &doomed);
        }
    }

    let detail = dropped
        .iter()
        .map(|(name, count)| format!("{name} x{count}"))
        .collect::<Vec<_>>()
        .join(", ");
    report.changes.push(format!(
        "Legacy blocks without an FO4 equivalent: detached {detail}"
    ));
    doomed.into_iter().map(|id| id as usize).collect()
}

fn null_doomed_refs(value: &mut NifValue, doomed: &HashSet<i32>) {
    match value {
        NifValue::Ref(id) if doomed.contains(id) => *id = -1,
        NifValue::Array(values) => {
            for value in values {
                null_doomed_refs(value, doomed);
            }
        }
        NifValue::Struct(fields) => {
            for value in fields.values_mut() {
                null_doomed_refs(value, doomed);
            }
        }
        _ => {}
    }
}

/// Fails the file rather than shipping a NIF the FO4 runtime cannot load. Otherwise the conversion phase
/// reports `failed=0` while writing meshes that render as the red "!" marker.
fn audit_fo4_block_types(nif: &NifFile, report: &mut ConvertFileReport) {
    let mut unsupported: BTreeMap<&str, usize> = BTreeMap::new();
    for block in &nif.blocks {
        if !crate::fo4_block_types::is_fo4_block_type(&block.type_name) {
            *unsupported.entry(block.type_name.as_str()).or_default() += 1;
        }
    }
    if unsupported.is_empty() {
        return;
    }
    let detail = unsupported
        .iter()
        .map(|(name, count)| format!("{name} x{count}"))
        .collect::<Vec<_>>()
        .join(", ");
    report.errors.push(format!(
        "block types absent from the FO4 runtime would fail the whole file load: {detail}"
    ));
}

fn collect_legacy_nested_refs(block: &NifBlock, references: &mut Vec<usize>) {
    let entries = match block.type_name.as_str() {
        "NiDefaultAVObjectPalette" => block.get_field("Objs"),
        "NiControllerSequence" => block.get_field("Controlled Blocks"),
        _ => None,
    };
    let Some(NifValue::Array(entries)) = entries else {
        return;
    };
    let field_names: &[&str] = if block.type_name == "NiDefaultAVObjectPalette" {
        &["AV Object"]
    } else {
        &["Interpolator", "Controller"]
    };
    for entry in entries {
        let NifValue::Struct(fields) = entry else {
            continue;
        };
        for field_name in field_names {
            if let Some(reference) = fields.get(*field_name).and_then(value_usize) {
                references.push(reference);
            }
        }
    }
}

/// A collision object named by the root whose Target is null: the source game follows the node's link, so the node is the
/// target.
fn retarget_ownerless_collision_objects(nif: &mut NifFile) {
    let owned: Vec<(usize, usize)> = nif
        .blocks
        .iter()
        .filter_map(|block| Some((field_ref(block, "Collision Object").filter(|id| *id >= 0)? as usize, block.block_id)))
        .collect();
    for (collision, owner) in owned {
        if let Some(block) = nif.blocks.get_mut(collision).filter(|block| field_ref(block, "Target").is_some_and(|id| id < 0)) {
            block.set_field("Target", NifValue::Ref(owner as i32));
        }
    }
}

fn field_ref(block: &NifBlock, name: &str) -> Option<i32> {
    value_ref(block.get_field(name))
}

fn value_ref(value: Option<&NifValue>) -> Option<i32> {
    match value? {
        NifValue::Ref(id) => Some(*id),
        NifValue::Int(id) => Some(*id as i32),
        NifValue::UInt(id) => Some(*id as i32),
        _ => None,
    }
}

fn value_usize(value: &NifValue) -> Option<usize> {
    match value {
        NifValue::Int(id) if *id >= 0 => Some(*id as usize),
        NifValue::UInt(id) => Some(*id as usize),
        NifValue::Ref(id) if *id >= 0 => Some(*id as usize),
        _ => None,
    }
}

fn value_u64(value: Option<&NifValue>) -> Option<u64> {
    match value? {
        NifValue::UInt(value) => Some(*value),
        NifValue::Int(value) if *value >= 0 => Some(*value as u64),
        NifValue::Ref(value) if *value >= 0 => Some(*value as u64),
        _ => None,
    }
}

fn value_array(value: Option<&NifValue>) -> Vec<NifValue> {
    match value {
        Some(NifValue::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

fn value_slice(value: Option<&NifValue>) -> &[NifValue] {
    match value {
        Some(NifValue::Array(items)) => items,
        _ => &[],
    }
}

fn ref_array(value: Option<&NifValue>) -> Vec<i32> {
    value_slice(value)
        .iter()
        .filter_map(|value| value_ref(Some(value)))
        .collect()
}

fn cloned_field(block: &NifBlock, name: &str) -> NifValue {
    block.get_field(name).cloned().unwrap_or(NifValue::Null)
}

fn string_field(block: &NifBlock, name: &str) -> Option<String> {
    match block.get_field(name)? {
        NifValue::String(value) => Some(value.trim_end_matches('\0').to_string()),
        _ => None,
    }
}

fn int_field(block: &NifBlock, name: &str) -> Option<i64> {
    block.get_field(name).map(NifValue::as_i64)
}

fn vec3_value(value: Option<&NifValue>) -> Option<[f32; 3]> {
    match value? {
        NifValue::Vec3(value) => Some(*value),
        NifValue::Struct(fields) => Some([
            value_f64(fields.get("x")).unwrap_or(0.0) as f32,
            value_f64(fields.get("y")).unwrap_or(0.0) as f32,
            value_f64(fields.get("z")).unwrap_or(0.0) as f32,
        ]),
        _ => None,
    }
}

fn color4_value(value: &NifValue) -> Option<NifValue> {
    match value {
        NifValue::Color4(value) => Some(NifValue::Color4(*value)),
        NifValue::Struct(fields) => Some(NifValue::Color4([
            value_f64(fields.get("r")).unwrap_or(1.0) as f32,
            value_f64(fields.get("g")).unwrap_or(1.0) as f32,
            value_f64(fields.get("b")).unwrap_or(1.0) as f32,
            value_f64(fields.get("a")).unwrap_or(1.0) as f32,
        ])),
        _ => None,
    }
}

fn tex_coord_value(value: Option<&NifValue>) -> Option<NifValue> {
    match value? {
        NifValue::Struct(fields) => {
            let u = value_f64(fields.get("u")).unwrap_or(0.0) as f32;
            let v = value_f64(fields.get("v")).unwrap_or(0.0) as f32;
            Some(tex_coord([u, v]))
        }
        NifValue::Vec3(value) => Some(tex_coord([value[0], value[1]])),
        _ => None,
    }
}

/// FNV shaders have no UV transform; Oblivion's prepared shaders carry their TexDesc transform here.
fn legacy_uv(block: &NifBlock, name: &str, default: [f32; 2]) -> NifValue {
    tex_coord_value(block.get_field(name)).unwrap_or_else(|| tex_coord(default))
}

fn tex_coord(uv: [f32; 2]) -> NifValue {
    let mut data = IndexMap::new();
    data.insert("u".to_string(), NifValue::Float(uv[0] as f64));
    data.insert("v".to_string(), NifValue::Float(uv[1] as f64));
    NifValue::Struct(data)
}

fn triangle(v1: i64, v2: i64, v3: i64) -> NifValue {
    let mut data = IndexMap::new();
    data.insert("v1".to_string(), NifValue::Int(v1));
    data.insert("v2".to_string(), NifValue::Int(v2));
    data.insert("v3".to_string(), NifValue::Int(v3));
    NifValue::Struct(data)
}

fn flag_names_to_bits(value: Option<&NifValue>, flags1: bool) -> u64 {
    match value {
        Some(NifValue::UInt(bits)) => *bits,
        Some(NifValue::Int(bits)) if *bits >= 0 => *bits as u64,
        Some(NifValue::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                NifValue::String(name) => flag_name_bit(name, flags1),
                _ => None,
            })
            .fold(0, |acc, bit| acc | (1u64 << bit)),
        Some(NifValue::String(name)) => flag_name_bit(name, flags1)
            .map(|bit| 1u64 << bit)
            .unwrap_or(0),
        _ => 0,
    }
}

fn flag_name_bit(name: &str, flags1: bool) -> Option<u64> {
    let key = name
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect::<String>();
    if flags1 {
        match key.as_str() {
            "specular" => Some(0),
            "skinned" => Some(1),
            "vertexalpha" => Some(3),
            "greyscaletopalettecolor" => Some(4),
            "greyscaletopalettealpha" => Some(5),
            "usefalloff" => Some(6),
            "environmentmapping" => Some(7),
            "rgbfalloff" => Some(8),
            "castshadows" => Some(9),
            "face" => Some(10),
            "modelspacenormals" => Some(12),
            "refraction" => Some(15),
            "hair" => Some(18),
            "skintint" => Some(21),
            "ownemit" => Some(22),
            "decal" => Some(26),
            "dynamicdecal" => Some(27),
            "externalemittance" => Some(29),
            "softeffect" => Some(30),
            "zbuffertest" => Some(31),
            _ => None,
        }
    } else {
        match key.as_str() {
            "zbufferwrite" => Some(0),
            "lodobjects" => Some(2),
            "nofade" => Some(3),
            "doublesided" => Some(4),
            "vertexcolors" => Some(5),
            "glowmap" => Some(6),
            "transformchanged" => Some(7),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::NifWriter;
    use crate::schema::NifSchema;

    #[test]
    fn replacing_many_block_refs_in_one_walk_matches_one_block_at_a_time() {
        let mut nif = NifFile::new("fnv");
        let palette_entry = |id: NifValue| NifValue::Struct(IndexMap::from([("AV Object".to_string(), id)]));
        nif.blocks[0].set_field(
            "Children",
            NifValue::Array(vec![NifValue::Ref(3), NifValue::Ref(4), NifValue::Ref(-1), NifValue::Ref(7)]),
        );
        nif.add_block(
            "NiDefaultAVObjectPalette",
            Some(IndexMap::from([(
                "Objs".to_string(),
                NifValue::Array(vec![palette_entry(NifValue::Int(4)), palette_entry(NifValue::UInt(5)), palette_entry(NifValue::Ref(3))]),
            )])),
        );
        nif.add_block(
            "NiNode",
            Some(IndexMap::from([
                ("Target".to_string(), NifValue::Ref(4)),
                ("Count".to_string(), NifValue::Int(3)),
                (
                    "Nested".to_string(),
                    NifValue::Struct(IndexMap::from([("Refs".to_string(), NifValue::Array(vec![NifValue::Ref(3), NifValue::Ref(5)]))])),
                ),
            ])),
        );

        let mut one_at_a_time = nif.clone();
        replace_block_ref(&mut one_at_a_time, 3, 10);
        replace_block_ref(&mut one_at_a_time, 4, 11);
        replace_block_refs(&mut nif, &HashMap::from([(3, 10), (4, 11)]));

        let fields = |nif: &NifFile| nif.blocks.iter().map(|block| block.fields.clone().into_iter().collect::<Vec<_>>()).collect::<Vec<_>>();
        assert_eq!(fields(&nif), fields(&one_at_a_time));
        assert_eq!(nif.blocks[0].get_field("Children"), Some(&NifValue::Array(vec![NifValue::Ref(10), NifValue::Ref(11), NifValue::Ref(-1), NifValue::Ref(7)])));
    }

    #[test]
    fn triangle_strips_keep_boundaries_winding_and_degenerate_positions() {
        use NifValue::{Array, Int, Null, Ref, UInt};
        let first = vec![Int(0), UInt(1), Int(-1), Ref(2), UInt(2), UInt(3), UInt(4)];
        let last = vec![UInt(5), Ref(6), UInt(7), UInt(8)];
        let expected = vec![triangle(0, 1, 2), triangle(3, 2, 4), triangle(5, 6, 7), triangle(7, 6, 8)];
        let mut block = NifBlock::new(0, "NiTriStripsData");
        block.set_field("Strip Lengths", Array(vec![UInt(1)]));
        block.set_field("Points", Array(vec![Array(vec![]), Array(first.clone()), Array(vec![UInt(99)]), Array(last.clone())]));
        assert_eq!(strips_data_triangles(&block), expected);

        let mut flat = first;
        flat.extend([Array(vec![UInt(55)]), Null, UInt(99)]);
        flat.extend(last);
        block.set_field("Points", Array(flat));
        block.set_field("Strip Lengths", Array(vec![UInt(0), UInt(6), Null, Int(-1), UInt(1), UInt(u64::MAX)]));
        assert_eq!(strips_data_triangles(&block), expected);
        block.set_field("Strip Lengths", Array(vec![UInt(3)]));
        assert_eq!(strips_data_triangles(&block), vec![triangle(0, 1, 2)]);
        block.set_field("Strip Lengths", Null);
        assert!(strips_data_triangles(&block).is_empty());
    }

    #[test]
    fn vertex_alpha_is_opaque_unless_the_legacy_shader_reads_it() {
        let mut nif = NifFile::new("fnv");
        let mut strip_for = |shader_flags: Vec<&str>| {
            let shader = nif.add_block("BSShaderPPLightingProperty", None);
            let names = shader_flags.into_iter().map(|name| NifValue::String(name.into())).collect();
            nif.blocks[shader].set_field("Shader Flags", NifValue::Array(names));
            let data = nif.add_block("NiTriStripsData", None);
            nif.blocks[data].set_field("Vertices", NifValue::Array(vec![NifValue::Vec3([0.0; 3]); 3]));
            nif.blocks[data].set_field("Vertex Colors", NifValue::Array(vec![NifValue::Color4([0.9, 0.6, 0.5, 0.0]); 3]));
            nif.blocks[data].set_field("Points", NifValue::Array(vec![NifValue::Array(vec![NifValue::UInt(0), NifValue::UInt(1), NifValue::UInt(2)])]));
            let strip = nif.add_block("NiTriStrips", None);
            nif.blocks[strip].set_field("Data", NifValue::Ref(data as i32));
            nif.blocks[strip].set_field("Properties", NifValue::Array(vec![NifValue::Ref(shader as i32)]));
        };
        strip_for(vec!["Specular", "Alpha_Texture", "ZBuffer_Test"]);
        strip_for(vec!["Vertex_Alpha", "ZBuffer_Test"]);

        strips_to_tri_shape(&mut nif, &mut ConvertFileReport::default());
        opaque_unflagged_legacy_vertex_alpha(&mut nif);

        // Block ids shift when the strips are removed, so find each shape by its shader's flags.
        let colors = |reads_vertex_alpha: bool| -> Vec<NifValue> {
            let shape = nif.blocks.iter().find(|b| {
                b.type_name == "BSTriShape"
                    && field_ref(b, "Shader Property").and_then(|id| nif.get_block(id as usize)).is_some_and(|shader| {
                        legacy_flag_name_present(shader, "Vertex_Alpha") == reads_vertex_alpha
                    })
            });
            value_slice(shape.unwrap().get_field("Vertex Data"))
                .iter()
                .map(|vertex| match vertex {
                    NifValue::Struct(fields) => fields["Vertex Colors"].clone(),
                    other => panic!("vertex is not a struct: {other:?}"),
                })
                .collect()
        };
        assert_eq!(colors(false), vec![NifValue::Color4([0.9, 0.6, 0.5, 1.0]); 3]);
        assert_eq!(colors(true), vec![NifValue::Color4([0.9, 0.6, 0.5, 0.0]); 3]);
    }

    #[test]
    fn hidden_strips_stay_hidden() {
        let mut nif = NifFile::new("fnv");
        let visible_data = nif.add_block("NiTriStripsData", None);
        let hidden_data = nif.add_block("NiTriStripsData", None);
        for (name, flags, data) in [
            ("Visible:0", 0x8000E_u64, visible_data),
            ("EmitterpStorm:0", 524303, hidden_data),
        ] {
            let strip = nif.add_block("NiTriStrips", None);
            nif.blocks[strip].set_field("Name", NifValue::String(name.into()));
            nif.blocks[strip].set_field("Flags", NifValue::UInt(flags));
            nif.blocks[strip].set_field("Data", NifValue::Ref(data as i32));
        }

        strips_to_tri_shape(&mut nif, &mut ConvertFileReport::default());

        let flags = |name: &str| {
            let shape = nif.blocks.iter().find(|b| {
                b.type_name == "BSTriShape" && string_field(b, "Name").as_deref() == Some(name)
            });
            value_u64(shape.unwrap().get_field("Flags"))
        };
        assert_eq!(flags("Visible:0"), Some(14));
        assert_eq!(flags("EmitterpStorm:0"), Some(15), "source Hidden bit 0 lost");
    }

    #[test]
    fn sequence_played_base_map_scroll_becomes_a_sequence_driven_uv_controller() {
        let mut nif = NifFile::new("fo4");
        let shader = nif.add_block("BSEffectShaderProperty", None);
        let shape = nif.add_block("BSTriShape", None);
        nif.blocks[shape].set_field("Name", NifValue::String("Storm:0".into()));
        nif.blocks[shape].set_field("Shader Property", NifValue::Ref(shader as i32));
        let scroll = nif.add_block("NiTextureTransformController", None);
        nif.blocks[scroll].set_field("Texture Slot", NifValue::String("BASE_MAP".into()));
        nif.blocks[scroll].set_field("Operation", NifValue::String("TT_TRANSLATE_U".into()));
        let rotate = nif.add_block("NiTextureTransformController", None);
        nif.blocks[rotate].set_field("Texture Slot", NifValue::String("BASE_MAP".into()));
        nif.blocks[rotate].set_field("Operation", NifValue::String("TT_ROTATE".into()));
        let sequence = nif.add_block("NiControllerSequence", None);
        let block = |controller: usize| {
            NifValue::Struct(IndexMap::from([
                ("Controller".to_string(), NifValue::Ref(controller as i32)),
                ("Node Name".to_string(), NifValue::String("Storm:0".into())),
                ("Property Type".to_string(), NifValue::String("NiTexturingProperty".into())),
                ("Controller Type".to_string(), NifValue::String("NiTextureTransformController".into())),
            ]))
        };
        nif.blocks[sequence].set_field("Controlled Blocks", NifValue::Array(vec![block(scroll), block(rotate)]));

        convert_legacy_material_controllers(&mut nif, &mut ConvertFileReport::default());

        let controller = &nif.blocks[scroll];
        assert_eq!(controller.type_name, "BSEffectShaderPropertyFloatController");
        assert_eq!(value_u64(controller.get_field("Controlled Variable")), Some(6), "U Offset");
        assert_eq!(field_ref(controller, "Target"), Some(shader as i32));
        assert_eq!(field_ref(&nif.blocks[shader], "Controller"), Some(scroll as i32));
        let blocks = value_array(nif.blocks[sequence].get_field("Controlled Blocks"));
        let NifValue::Struct(fields) = &blocks[0] else { panic!("bad controlled block") };
        assert_eq!(fields.get("Property Type").and_then(nif_value_string), Some("BSEffectShaderProperty"));
        assert_eq!(fields.get("Controller Type").and_then(nif_value_string), Some("BSEffectShaderPropertyFloatController"));
        assert_eq!(fields.get("Controller ID").and_then(nif_value_string), Some("6"));
        assert_eq!(nif.blocks[rotate].type_name, "NiTextureTransformController", "FO4 has no UV rotation controller");
    }

    #[test]
    fn a_scroll_shared_by_several_shapes_drives_every_shape_shader() {
        let mut nif = NifFile::new("fo4");
        let shaders = ["Gust01:0", "Gust02:0"].map(|name| {
            let shader = nif.add_block("BSEffectShaderProperty", None);
            let shape = nif.add_block("BSTriShape", None);
            nif.blocks[shape].set_field("Name", NifValue::String(name.into()));
            nif.blocks[shape].set_field("Shader Property", NifValue::Ref(shader as i32));
            shader
        });
        let blend = nif.add_block("NiBlendFloatInterpolator", None);
        let scroll = nif.add_block("NiTextureTransformController", None);
        nif.blocks[scroll].set_field("Operation", NifValue::String("TT_TRANSLATE_U".into()));
        nif.blocks[scroll].set_field("Interpolator", NifValue::Ref(blend as i32));
        for shape in ["Gust01:0", "Gust02:0"] {
            tag_legacy_controller_shape(&mut nif.blocks[scroll], shape);
        }
        let keys = nif.add_block("NiFloatInterpolator", None);
        let sequence = nif.add_block("NiControllerSequence", None);
        let block = NifValue::Struct(IndexMap::from([
            ("Interpolator".to_string(), NifValue::Ref(keys as i32)),
            ("Controller".to_string(), NifValue::Ref(scroll as i32)),
            ("Node Name".to_string(), NifValue::String("Gust01:0".into())),
            ("Property Type".to_string(), NifValue::String("NiTexturingProperty".into())),
            ("Controller Type".to_string(), NifValue::String("NiTextureTransformController".into())),
        ]));
        nif.blocks[sequence].set_field("Controlled Blocks", NifValue::Array(vec![block]));

        convert_legacy_material_controllers(&mut nif, &mut ConvertFileReport::default());

        let controllers = shaders.map(|shader| field_ref(&nif.blocks[shader], "Controller").unwrap() as usize);
        assert_eq!(controllers[0], scroll);
        assert_ne!(controllers[1], scroll, "the second gust needs its own controller");
        for (shader, controller) in shaders.iter().zip(controllers) {
            let controller = &nif.blocks[controller];
            assert_eq!(controller.type_name, "BSEffectShaderPropertyFloatController");
            assert_eq!(field_ref(controller, "Target"), Some(*shader as i32));
            assert_eq!(value_u64(controller.get_field("Controlled Variable")), Some(6));
        }
        let blends = controllers.map(|id| field_ref(&nif.blocks[id], "Interpolator").unwrap());
        assert_ne!(blends[0], blends[1], "each controller blends on its own interpolator");
        let blocks = value_array(nif.blocks[sequence].get_field("Controlled Blocks"));
        let played = blocks
            .iter()
            .map(|block| match block {
                NifValue::Struct(fields) => (
                    fields.get("Node Name").and_then(nif_value_string).unwrap().to_owned(),
                    value_ref(fields.get("Controller")).unwrap() as usize,
                    value_ref(fields.get("Interpolator")).unwrap(),
                    fields.get("Property Type").and_then(nif_value_string).unwrap().to_owned(),
                ),
                other => panic!("bad controlled block {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(played.len(), 2);
        assert_eq!((played[0].0.as_str(), played[0].1), ("Gust01:0", controllers[0]));
        assert_eq!((played[1].0.as_str(), played[1].1), ("Gust02:0", controllers[1]));
        assert_ne!(played[0].2, played[1].2, "each controlled block keys its own interpolator");
        assert!(played.iter().all(|block| block.3 == "BSEffectShaderProperty"));
    }

    #[test]
    fn animated_emit_on_a_glow_mapped_lit_shape_takes_the_fo4_glow_technique() {
        fn lit_shape(nif: &mut NifFile, name: &str, glow_map: &str, env: bool) -> usize {
            let texture_set = nif.add_block("BSShaderTextureSet", None);
            let textures = ["d.dds", "n.dds", glow_map].map(|path| NifValue::String(path.into()));
            nif.blocks[texture_set].set_field("Textures", NifValue::Array(textures.to_vec()));
            let shader = nif.add_block("BSLightingShaderProperty", None);
            let flags_1 = SLSF1_SPECULAR | SLSF1_SKINNED | if env { SLSF1_ENVIRONMENT_MAPPING } else { 0 };
            let shader_type = if env { BSLSP_SHADER_TYPE_ENVIRONMENT_MAP } else { BSLSP_SHADER_TYPE_DEFAULT };
            for (field, value) in [
                ("Shader Type", shader_type),
                ("Shader Flags 1", flags_1),
                ("Shader Flags 1:FO4", flags_1),
                ("Shader Flags 2", 1),
                ("Shader Flags 2:FO4", 1),
            ] {
                nif.blocks[shader].set_field(field, NifValue::UInt(value));
            }
            if env {
                nif.blocks[shader].set_field("Environment Map Scale", NifValue::Float(1.0));
            }
            nif.blocks[shader].set_field("Texture Set", NifValue::Ref(texture_set as i32));
            let shape = nif.add_block("BSTriShape", None);
            nif.blocks[shape].set_field("Name", NifValue::String(name.into()));
            nif.blocks[shape].set_field("Shader Property", NifValue::Ref(shader as i32));
            shader
        }
        let mut nif = NifFile::new("fo4");
        let doors = lit_shape(&mut nif, "Doors01:0", "VoiceMask.dds", true);
        let dome = lit_shape(&mut nif, "Dome:0", "", true);
        let body = lit_shape(&mut nif, "robotMain02:0", "VoiceMask.dds", false);
        let rim = lit_shape(&mut nif, "Rim:0", "", true);
        let dome_set = nif.blocks[dome].get_field("Texture Set").cloned().unwrap();
        nif.blocks[rim].set_field("Texture Set", dome_set);
        for shape in ["Doors01:0", "Dome:0"] {
            let controller = nif.add_block("NiMaterialColorController", None);
            tag_legacy_controller_shape(&mut nif.blocks[controller], shape);
            nif.blocks[controller].set_field("Target Color", NifValue::String("TC_SELF_ILLUM".into()));
        }
        let body_before = nif.blocks[body].fields.clone();
        let rim_before = nif.blocks[rim].fields.clone();

        convert_legacy_material_controllers(&mut nif, &mut ConvertFileReport::default());

        let shader = &nif.blocks[doors];
        assert_eq!(value_u64(shader.get_field("Shader Type")), Some(BSLSP_SHADER_TYPE_GLOW));
        for field in ["Shader Flags 1", "Shader Flags 1:FO4"] {
            assert_eq!(value_u64(shader.get_field(field)), Some(SLSF1_SPECULAR | SLSF1_SKINNED | SLSF1_OWN_EMIT), "{field}");
        }
        for field in ["Shader Flags 2", "Shader Flags 2:FO4"] {
            assert_eq!(value_u64(shader.get_field(field)), Some(1 | SLSF2_GLOW_MAP), "{field}");
        }
        assert!(shader.get_field("Environment Map Scale").is_none(), "type 1 tail left on a glow shader");
        let controller = &nif.blocks[field_ref(shader, "Controller").unwrap() as usize];
        assert_eq!(controller.type_name, "BSLightingShaderPropertyColorController");

        let glow_map = |shader: usize| {
            let set = field_ref(&nif.blocks[shader], "Texture Set").unwrap() as usize;
            value_array(nif.blocks[set].get_field("Textures"))[2].clone()
        };
        assert_eq!(glow_map(doors), NifValue::String("VoiceMask.dds".into()));
        assert_eq!(value_u64(nif.blocks[dome].get_field("Shader Type")), Some(BSLSP_SHADER_TYPE_GLOW));
        assert_eq!(glow_map(dome), NifValue::String("d.dds".into()), "without a glow map the emissive lights the diffuse");
        assert_eq!(nif.blocks[rim].fields, rim_before, "no animated emit");
        assert_eq!(glow_map(rim), NifValue::String(String::new()), "a shape sharing the texture set does not start to glow");
        assert_eq!(nif.blocks[body].fields, body_before, "no animated emit");
    }

    #[test]
    fn unnamed_scene_objects_get_names_and_named_ones_keep_theirs() {
        let mut nif = NifFile::new("fo4");
        let root = nif.add_block("BSMasterParticleSystem", None);
        let system = nif.add_block("NiParticleSystem", None);
        nif.blocks[system].set_field("Name", NifValue::String(String::new()));
        let bone = nif.add_block("NiNode", None);
        nif.blocks[bone].set_field("Name", NifValue::String("Bip01".into()));
        let data = nif.add_block("NiPSysData", None);

        name_unnamed_av_objects(&mut nif, &mut ConvertFileReport::default());

        assert_eq!(string_field(&nif.blocks[root], "Name").as_deref(), Some(format!("BSMasterParticleSystem:{root}").as_str()));
        assert_eq!(string_field(&nif.blocks[system], "Name").as_deref(), Some(format!("NiParticleSystem:{system}").as_str()));
        assert_eq!(string_field(&nif.blocks[bone], "Name").as_deref(), Some("Bip01"));
        assert!(string_field(&nif.blocks[data], "Name").is_none());
        let reloaded = NifFile::from_bytes(&nif.to_bytes().unwrap(), None).unwrap();
        assert_eq!(string_field(&reloaded.blocks[root], "Name").as_deref(), Some(format!("BSMasterParticleSystem:{root}").as_str()));
    }

    #[test]
    fn oblivion_particle_data_is_written_at_the_fo4_size() {
        // 20 particles with vertex and colour arrays, no BS fields.
        let mut nif = NifFile::new("fo4");
        let data = nif.add_block("NiPSysData", None);
        let block = &mut nif.blocks[data];
        for fo4_only in ["BS Max Vertices", "BS Data Flags", "Num Subtexture Offsets"] {
            block.fields.shift_remove(fo4_only);
        }
        block.set_field("Num Vertices", NifValue::UInt(20));
        block.set_field("Has Vertices", NifValue::Bool(true));
        block.set_field("Vertices", NifValue::Array(vec![NifValue::Vec3([0.0; 3]); 20]));
        block.set_field("Has Vertex Colors", NifValue::Bool(true));
        block.set_field("Vertex Colors", NifValue::Array(vec![NifValue::Color4([0.0; 4]); 20]));
        block.set_field("Data Flags", NifValue::UInt(0));

        normalize_legacy_particle_systems(&mut nif, &mut ConvertFileReport::default());

        let reloaded = NifFile::from_bytes(&nif.to_bytes().unwrap(), None).unwrap();
        assert_eq!(reloaded.header.block_sizes[data], 70, "vanilla FO4 NiPSysData without subtexture offsets");
        assert_eq!(value_u64(reloaded.blocks[data].get_field("BS Max Vertices")), Some(20));
    }

    #[test]
    fn oblivion_animations_and_particles_come_out_named_and_at_the_fo4_size() {
        for (version, packed, user, bs) in [((20, 0, 0, 5), 0x1400_0005, 11, 11), ((10, 2, 0, 0), 0x0A02_0000, 10, 9), ((10, 1, 0, 106), 0x0A01_006A, 10, 5)] {
            let mut nif = NifFile::new("oblivion");
            (nif.header.version, nif.header.version_packed) = (version, packed);
            (nif.header.user_version, nif.header.bs_version) = (user, bs);
            // The default root has FO4's fields only.
            crate::io::writer::fill_absent_fields(&mut nif.blocks[0], &nif.header, &crate::schema::SCHEMA);
            let mut add = |kind: &str, fields: Vec<(&str, NifValue)>| {
                let id = nif.add_block(kind, None);
                for (name, value) in fields {
                    nif.blocks[id].set_field(name, value);
                }
                NifValue::Ref(id as i32)
            };
            let refs = |ids: &[&NifValue]| NifValue::Array(ids.iter().map(|id| (*id).clone()).collect());
            let text = |value: &str| NifValue::String(value.to_string());
            let lid = add("NiNode", vec![("Name", text("Lid"))]);
            let interpolator = add("NiTransformInterpolator", vec![]);
            let palette = NifValue::Struct(IndexMap::from([("Palette".to_string(), text("Lid\0NiTransformController\0"))]));
            let palette = add("NiStringPalette", vec![("Palette", palette)]);
            // Each version writes its own form of the two fields: "Manager Controlled" or flags, names or palette offsets.
            let managed = ("Manager Controlled", NifValue::Bool(true));
            let blend = add("NiBlendTransformInterpolator", vec![("Flags", NifValue::UInt(1)), managed.clone()]);
            let flags = NifValue::UInt(if packed < 0x0A02_0000 { 0xC } else { 0x2C });
            let controller = add("NiTransformController", vec![("Flags", flags), managed, ("Interpolator", blend)]);
            let entry = NifValue::Struct(IndexMap::from([
                ("Interpolator".to_string(), interpolator),
                ("Controller".to_string(), controller),
                ("Node Name".to_string(), text("Lid")),
                ("Controller Type".to_string(), text("NiTransformController")),
                ("String Palette".to_string(), palette.clone()),
                ("Node Name Offset".to_string(), NifValue::UInt(0)),
                ("Property Type Offset".to_string(), NifValue::UInt(u32::MAX.into())),
                ("Controller Type Offset".to_string(), NifValue::UInt(4)),
                ("Controller ID Offset".to_string(), NifValue::UInt(u32::MAX.into())),
                ("Interpolator ID Offset".to_string(), NifValue::UInt(u32::MAX.into())),
            ]));
            let sequence = add("NiControllerSequence", vec![
                ("Name", text("Open")), ("Num Controlled Blocks", NifValue::UInt(1)), ("Controlled Blocks", NifValue::Array(vec![entry])), ("String Palette", palette),
            ]);
            let manager = add("NiControllerManager", vec![("Num Controller Sequences", NifValue::UInt(1)), ("Controller Sequences", refs(&[&sequence]))]);
            let modifiers = ["NiPSysBoxEmitter", "NiPSysGrowFadeModifier", "NiPSysGravityModifier"].map(|kind| add(kind, vec![]));
            let data = add("NiPSysData", vec![]);
            let system = add("NiParticleSystem", vec![
                ("Name", text("Smoke")), ("Data", data), ("Num Modifiers", NifValue::UInt(3)), ("Modifiers", refs(&modifiers.each_ref())),
            ]);
            let root = add("NiNode", vec![
                ("Name", text("Chest")), ("Controller", manager), ("Num Children", NifValue::UInt(2)), ("Children", refs(&[&lid, &system])),
            ]);
            nif.header.footer_roots = vec![value_ref(Some(&root)).unwrap()];

            let temp = tempfile::tempdir().unwrap();
            let (source, output) = (temp.path().join("chest.nif"), temp.path().join("chest-fo4.nif"));
            std::fs::write(&source, nif.to_bytes().unwrap()).unwrap();
            let report = convert_nif_file(&source, &output, "oblivion", "fo4", None, &ConvertFileOptions::default()).unwrap();
            assert!(report.supported && report.errors.is_empty(), "{:?}", report.errors);
            let bytes = std::fs::read(&output).unwrap();
            assert_eq!(crate::fo4_layout::faults(&bytes).unwrap(), Vec::<String>::new(), "{version:?}");
            let converted = NifFile::from_bytes(&bytes, None).unwrap();
            let block = |kind: &str| converted.blocks.iter().find(|block| block.type_name == kind).unwrap_or_else(|| panic!("{kind} {version:?}"));
            for (kind, size) in [("NiPSysGrowFadeModifier", 29), ("NiPSysGravityModifier", 50), ("NiBlendTransformInterpolator", 6)] {
                assert_eq!(converted.header.block_sizes[block(kind).block_id], size, "{kind} {version:?}");
            }
            assert_eq!(value_u64(block("NiTransformController").get_field("Flags")), Some(0x2C), "driven by the manager {version:?}");
            assert_eq!(block("NiPSysGrowFadeModifier").get_field("Base Scale"), Some(&NifValue::Float(0.0)), "particles shrink to nothing, as in Oblivion");
            let NifValue::Struct(entry) = &value_array(block("NiControllerSequence").get_field("Controlled Blocks"))[0] else { panic!() };
            assert_eq!((&entry["Node Name"], &entry["Controller Type"]), (&text("Lid"), &text("NiTransformController")));
            assert_eq!((&entry["Property Type"], &entry["Interpolator ID"]), (&NifValue::Null, &NifValue::Null), "{version:?}");
        }
    }

    #[test]
    fn nameless_animation_entries_and_shared_shaders_of_a_mod_model_are_repaired() {
        let text = |value: &str| NifValue::String(value.to_string());
        let refs = |ids: &[usize]| NifValue::Array(ids.iter().map(|id| NifValue::Ref(*id as i32)).collect());
        let mut nif = NifFile::new("fnv");
        let mut add = |kind: &str, fields: Vec<(&str, NifValue)>| {
            let id = nif.add_block(kind, None);
            for (name, value) in fields {
                nif.blocks[id].set_field(name, value);
            }
            id
        };
        let unnamed = add("NiNode", vec![]);
        let shader = add("BSShaderPPLightingProperty", vec![]);
        let geometry = add("NiTriShapeData", vec![
            ("Num Vertices", NifValue::UInt(3)),
            ("Has Vertices", NifValue::Bool(true)),
            ("Vertices", NifValue::Array(vec![NifValue::Vec3([0.0; 3]), NifValue::Vec3([1.0, 0.0, 0.0]), NifValue::Vec3([0.0, 1.0, 0.0])])),
            ("Num Triangles", NifValue::UInt(1)),
            ("Num Triangle Points", NifValue::UInt(3)),
            ("Has Triangles", NifValue::Bool(true)),
            ("Triangles", NifValue::Array(vec![triangle(0, 1, 2)])),
        ]);
        let shapes = ["Left", "Right"].map(|name| {
            add("NiTriShape", vec![
                ("Name", text(name)), ("Data", NifValue::Ref(geometry as i32)), ("Num Properties", NifValue::UInt(1)), ("Properties", refs(&[shader])),
            ])
        });
        let sparks = add("NiParticleSystem", vec![("Name", text("Sparks")), ("Num Properties", NifValue::UInt(1)), ("Properties", refs(&[shader]))]);
        let interpolators = [(); 3].map(|()| add("NiTransformInterpolator", vec![]));
        let controller = add("NiTransformController", vec![("Flags", NifValue::UInt(0x2C)), ("Target", NifValue::Ref(unnamed as i32))]);
        let several = add("NiMultiTargetTransformController", vec![("Flags", NifValue::UInt(0x2C)), ("Target", NifValue::Ref(shapes[0] as i32))]);
        let entry = |interpolator: usize, controller: i32, node: NifValue| {
            NifValue::Struct(IndexMap::from([
                ("Interpolator".to_string(), NifValue::Ref(interpolator as i32)),
                ("Controller".to_string(), NifValue::Ref(controller)),
                ("Node Name".to_string(), node),
                ("Controller Type".to_string(), text("NiTransformController")),
            ]))
        };
        let entries = vec![
            entry(interpolators[0], controller as i32, NifValue::Null),
            entry(interpolators[1], several as i32, NifValue::Null),
            entry(interpolators[2], -1, NifValue::Null),
            entry(interpolators[2], -1, text("Left")),
        ];
        let sequence = add("NiControllerSequence", vec![
            ("Name", text("Open")), ("Num Controlled Blocks", NifValue::UInt(4)), ("Controlled Blocks", NifValue::Array(entries)),
        ]);
        let manager = add("NiControllerManager", vec![("Num Controller Sequences", NifValue::UInt(1)), ("Controller Sequences", refs(&[sequence]))]);
        let root = add("BSFadeNode", vec![
            ("Name", text("Crate")), ("Controller", NifValue::Ref(manager as i32)),
            ("Num Children", NifValue::UInt(4)), ("Children", refs(&[unnamed, shapes[0], shapes[1], sparks])),
        ]);
        nif.header.footer_roots = vec![root as i32];

        let temp = tempfile::tempdir().unwrap();
        let (source, output) = (temp.path().join("crate.nif"), temp.path().join("crate-fo4.nif"));
        std::fs::write(&source, nif.to_bytes().unwrap()).unwrap();
        let report = convert_nif_file(&source, &output, "fnv", "fo4", None, &ConvertFileOptions::default()).unwrap();
        assert!(report.supported && report.errors.is_empty(), "{:?}", report.errors);
        let bytes = std::fs::read(&output).unwrap();
        assert_eq!(crate::fo4_layout::faults(&bytes).unwrap(), Vec::<String>::new());

        let converted = NifFile::from_bytes(&bytes, None).unwrap();
        let sequence = converted.blocks.iter().find(|block| block.type_name == "NiControllerSequence").unwrap();
        let names = value_array(sequence.get_field("Controlled Blocks")).iter().map(|entry| {
            let NifValue::Struct(fields) = entry else { panic!() };
            nif_value_string(&fields["Node Name"]).unwrap().to_owned()
        }).collect::<Vec<_>>();
        assert_eq!(names.len(), 2, "the entries without a node to name are dropped: {names:?}");
        assert!(converted.blocks.iter().any(|block| block.type_name == "NiNode" && string_field(block, "Name").as_ref() == Some(&names[0])), "{names:?}");
        assert_eq!(names[1], "Left");
        let shaders = converted.blocks.iter().filter_map(|block| field_ref(block, "Shader Property")).filter(|id| *id >= 0).collect::<Vec<_>>();
        assert_eq!((shaders.len(), shaders.iter().collect::<HashSet<_>>().len()), (3, 3), "both shapes and the particles draw");
    }

    #[test]
    fn fo76_sky_shaders_get_fo4_flags_and_broken_shapes_come_out_empty() {
        let mut nif = NifFile::new("fo4");
        let sky = nif.add_block("BSSkyShaderProperty", None);
        nif.blocks[sky].fields.retain(|name, _| !name.starts_with("Shader Flags"));
        let shape = nif.add_block("BSTriShape", None);
        for (field, value) in [("Vertex Desc", 0x41B << 44 | 9), ("Num Vertices", 1), ("Num Triangles", 0), ("Data Size", 36)] {
            nif.blocks[shape].set_field(field, NifValue::UInt(value));
        }
        nif.blocks[shape].set_field("Vertex Data", NifValue::Bytes(vec![0; 28]));
        nif.blocks[shape].remainder = vec![0; 8];

        clear_fo76_shapes_with_broken_vertices(&mut nif, &mut ConvertFileReport::default());
        complete_blocks_for_header(&mut nif, &mut ConvertFileReport::default());

        let bytes = nif.to_bytes().unwrap();
        assert_eq!(crate::fo4_layout::faults(&bytes).unwrap(), Vec::<String>::new());
        let reloaded = NifFile::from_bytes(&bytes, None).unwrap();
        let flags = |field| value_u64(reloaded.blocks[sky].get_field(field));
        assert_eq!((flags("Shader Flags 1"), flags("Shader Flags 2")), (Some(0x8000_0000), Some(0x21)));
        assert_eq!(value_u64(reloaded.blocks[shape].get_field("Num Vertices")), Some(0));
    }

    #[test]
    fn legacy_multibound_nodes_get_the_culling_mode_fo4_reads() {
        let mut nif = NifFile::new("fo4");
        let root_fields = nif.blocks[0].fields.clone();
        let node = nif.add_block("BSMultiBoundNode", Some(root_fields));
        nif.blocks[node].set_field("Multi Bound", NifValue::Ref(-1));
        nif.blocks[node].fields.shift_remove("Culling Mode");
        let short_size = {
            let bytes = nif.to_bytes().unwrap();
            NifFile::from_bytes(&bytes, None).unwrap().header.block_sizes[node]
        };

        complete_blocks_for_header(&mut nif, &mut ConvertFileReport::default());

        let reloaded = NifFile::from_bytes(&nif.to_bytes().unwrap(), None).unwrap();
        assert_eq!(reloaded.header.block_sizes[node], short_size + 4);
        assert_eq!(reloaded.blocks[node].get_field("Culling Mode").map(|v| v.as_i64()), Some(0));
    }

    #[test]
    fn reference_nifs_parse_once_and_report_the_loader_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reference.nif");
        NifFile::new("fo4").save(Some(path.clone())).unwrap();
        let references = ReferenceNifs::default();
        let first = references.load(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(Arc::ptr_eq(&first, &references.load(&path).unwrap()));

        let missing = directory.path().join("missing.nif");
        assert_eq!(references.load(&missing).unwrap_err(), NifFile::load(missing.clone()).unwrap_err().to_string());
    }


    #[path = "nuke_effects.rs"]
    mod nuke_effects;

    #[path = "serialized_geometry.rs"]
    mod serialized_geometry;

    #[path = "source_triangles.rs"]
    mod source_triangles;

    #[test]
    fn material_handoff_matches_staged_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        for game in ["fnv", "fo3", "oblivion"] {
            let mut nif = NifFile::new(game);
            let root = nif.add_block("NiNode", None);
            nif.blocks[root].set_field("Name", NifValue::String("root".into()));
            let source = temp.path().join(format!("{game}.nif"));
            let output = temp.path().join(format!("{game}-fo4.nif"));
            let staged = temp.path().join(format!("{game}-staged.nif"));
            std::fs::write(&source, nif.to_bytes().unwrap()).unwrap();
            let options = ConvertFileOptions::default();
            let report = convert_nif_file(&source, &output, game, "fo4", None, &options).unwrap();
            let (direct_report, direct) = convert_nif_file_for_materials(&source, &staged, game, "fo4", &options).unwrap();
            assert!(report.supported && direct_report.supported);
            assert_eq!(report.errors, direct_report.errors);
            assert_eq!(report.warnings, direct_report.warnings);
            assert!(!staged.exists());
            let mut roundtripped = NifFile::load(output).unwrap();
            assert_eq!(roundtripped.to_bytes().unwrap(), direct.unwrap().to_bytes().unwrap());
        }
    }

    #[test]
    fn final_dependencies_match_written_outputs_for_every_fo4_source_pair() {
        let temp = tempfile::tempdir().unwrap();
        for game in ["fo76", "skyrimse", "fnv", "fo3"] {
            let mut nif = NifFile::new(game);
            let root = nif.add_block("NiNode", None);
            nif.blocks[root].set_field("Name", NifValue::String("root".into()));
            let source = temp.path().join(format!("{game}.nif"));
            let output = temp.path().join(format!("{game}-fo4.nif"));
            std::fs::write(&source, nif.to_bytes().unwrap()).unwrap();
            let report = convert_nif_file(
                &source,
                &output,
                game,
                "fo4",
                None,
                &ConvertFileOptions::default(),
            )
            .unwrap();
            assert!(report.supported, "{game}: {:?}", report.errors);
            let captured = report.final_dependencies.unwrap();
            let bytes = source_vfs::read(&output).unwrap();
            let actual = NifFile::from_bytes(&bytes, Some(output)).unwrap();
            assert_eq!(captured.digest, *blake3::hash(&bytes).as_bytes());
            assert_eq!(
                captured.materials,
                actual.referenced_asset_paths().materials
            );
        }
    }

    fn test_vertex(uv: [f64; 2], normal: [f32; 3], color: [f32; 4], weights: [f64; 4]) -> NifValue {
        NifValue::Struct(IndexMap::from([
            ("Vertex".to_string(), NifValue::Vec3([1.0, 2.0, 3.0])),
            (
                "UV".to_string(),
                NifValue::Array(uv.into_iter().map(NifValue::Float).collect()),
            ),
            ("Normal".to_string(), NifValue::Vec3(normal)),
            ("Vertex Colors".to_string(), NifValue::Color4(color)),
            (
                "Bone Weights".to_string(),
                NifValue::Array(weights.into_iter().map(NifValue::Float).collect()),
            ),
            (
                "Bone Indices".to_string(),
                NifValue::Array([0, 1, 2, 3].into_iter().map(NifValue::UInt).collect()),
            ),
        ]))
    }

    fn test_triangle(v1: u64, v2: u64, v3: u64) -> NifValue {
        NifValue::Struct(IndexMap::from([
            ("v1".to_string(), NifValue::UInt(v1)),
            ("v2".to_string(), NifValue::UInt(v2)),
            ("v3".to_string(), NifValue::UInt(v3)),
        ]))
    }

    #[test]
    fn exact_vertex_dedup_contract() {
        let base = test_vertex(
            [0.0, 0.0],
            [0.0, 0.0, 1.0],
            [1.0, 1.0, 1.0, 1.0],
            [1.0, 0.0, 0.0, 0.0],
        );
        let different_uv = test_vertex(
            [1.0, 0.0],
            [0.0, 0.0, 1.0],
            [1.0, 1.0, 1.0, 1.0],
            [1.0, 0.0, 0.0, 0.0],
        );
        let different_normal = test_vertex(
            [0.0, 0.0],
            [0.0, 1.0, 0.0],
            [1.0, 1.0, 1.0, 1.0],
            [1.0, 0.0, 0.0, 0.0],
        );
        let different_color = test_vertex(
            [0.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.5, 1.0, 1.0, 1.0],
            [1.0, 0.0, 0.0, 0.0],
        );
        let different_weights = test_vertex(
            [0.0, 0.0],
            [0.0, 0.0, 1.0],
            [1.0, 1.0, 1.0, 1.0],
            [0.5, 0.5, 0.0, 0.0],
        );
        let mut nif = NifFile::new("fo4");
        let shape_id = nif.add_block("BSTriShape", None);
        let vertices = vec![
            base.clone(),
            base,
            different_uv,
            different_normal,
            different_color,
            different_weights,
        ];
        nif.blocks[shape_id].set_field("Vertex Desc", NifValue::UInt(0x65));
        nif.blocks[shape_id].set_field("Num Vertices", NifValue::UInt(vertices.len() as u64));
        nif.blocks[shape_id].set_field("Vertex Data", NifValue::Array(vertices));
        nif.blocks[shape_id].set_field("Triangles", NifValue::Array(vec![test_triangle(0, 1, 5)]));
        nif.blocks[shape_id].set_field("Num Triangles", NifValue::UInt(1));
        nif.blocks[shape_id].set_field("Data Size", NifValue::UInt(0));

        {
            let mut nif = nif.clone();
            let emitter = nif.add_block("NiPSysMeshEmitter", None);
            nif.blocks[emitter].set_field("Emitter Meshes", NifValue::Array(vec![NifValue::Ref(shape_id as i32)]));
            deduplicate_fo76_exact_vertices(&mut nif, &mut ConvertFileReport::default());
            assert_eq!(value_u64(nif.blocks[shape_id].get_field("Num Vertices")), Some(6));
        }

        let mut report = ConvertFileReport::default();
        deduplicate_fo76_exact_vertices(&mut nif, &mut report);

        assert_eq!(
            value_u64(nif.blocks[shape_id].get_field("Num Vertices")),
            Some(5)
        );
        assert_eq!(
            value_array(nif.blocks[shape_id].get_field("Vertex Data")).len(),
            5
        );
        assert_eq!(
            value_array(nif.blocks[shape_id].get_field("Triangles")),
            vec![test_triangle(0, 0, 4)]
        );
        assert!(
            report
                .changes
                .iter()
                .any(|change| change.contains("collapsed 1"))
        );

        {
            let duplicate = test_vertex(
                [0.0, 0.0],
                [0.0, 0.0, 1.0],
                [1.0, 1.0, 1.0, 1.0],
                [1.0, 0.0, 0.0, 0.0],
            );
            let unique = test_vertex(
                [1.0, 0.0],
                [0.0, 0.0, 1.0],
                [1.0, 1.0, 1.0, 1.0],
                [1.0, 0.0, 0.0, 0.0],
            );
            let mut nif = NifFile::new("fo4");
            let shape_id = nif.add_block("BSTriShape", None);
            let skin_id = nif.add_block("NiSkinInstance", None);
            let partition_id = nif.add_block("NiSkinPartition", None);
            nif.blocks[shape_id].set_field("Skin", NifValue::Ref(skin_id as i32));
            nif.blocks[shape_id].set_field("Vertex Desc", NifValue::UInt(0x65));
            nif.blocks[shape_id].set_field("Num Vertices", NifValue::UInt(3));
            nif.blocks[shape_id].set_field(
                "Vertex Data",
                NifValue::Array(vec![duplicate.clone(), duplicate, unique]),
            );
            nif.blocks[shape_id]
                .set_field("Triangles", NifValue::Array(vec![test_triangle(0, 1, 2)]));
            nif.blocks[skin_id].set_field("Skin Partition", NifValue::Ref(partition_id as i32));
            nif.blocks[partition_id].set_field(
                "Partitions",
                NifValue::Array(vec![NifValue::Struct(IndexMap::from([(
                    "Vertex Map".to_string(),
                    NifValue::Array(vec![
                        NifValue::UInt(0),
                        NifValue::UInt(1),
                        NifValue::UInt(2),
                    ]),
                )]))]),
            );

            deduplicate_fo76_exact_vertices(&mut nif, &mut ConvertFileReport::default());

            let Some(NifValue::Array(partitions)) =
                nif.blocks[partition_id].get_field("Partitions")
            else {
                panic!("missing skin partitions");
            };
            let NifValue::Struct(partition) = &partitions[0] else {
                panic!("skin partition must be a struct");
            };
            assert_eq!(
                partition.get("Vertex Map"),
                Some(&NifValue::Array(vec![
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                    NifValue::UInt(1),
                ]))
            );
        }

        let vertex = test_vertex(
            [0.0, 0.0],
            [0.0, 0.0, 1.0],
            [1.0, 1.0, 1.0, 1.0],
            [1.0, 0.0, 0.0, 0.0],
        );
        let vertices = NifValue::Array(vec![vertex.clone(), vertex]);
        let mut nif = NifFile::new("fo4");
        let shape_id = nif.add_block("BSTriShape", None);
        nif.blocks[shape_id].set_field(
            "Particle Vertices",
            NifValue::Array(vec![NifValue::Vec3([0.0, 0.0, 0.0])]),
        );
        nif.blocks[shape_id].set_field("Vertex Data", vertices.clone());
        let mut report = ConvertFileReport::default();

        deduplicate_fo76_exact_vertices(&mut nif, &mut report);

        assert_eq!(
            nif.blocks[shape_id].get_field("Vertex Data"),
            Some(&vertices)
        );
        assert!(report.changes.is_empty());

        let nan_bits = 0x7ff8_0000_0000_0042;
        let first = NifValue::Float(f64::from_bits(nan_bits));
        let second = NifValue::Float(f64::from_bits(nan_bits));
        assert_eq!(
            conversion_value_hash(&first),
            conversion_value_hash(&second)
        );
        assert_ne!(first, second);
        let mut nif = NifFile::new("fo4");
        let shape_id = nif.add_block("BSTriShape", None);
        nif.blocks[shape_id].set_field("Num Vertices", NifValue::UInt(2));
        nif.blocks[shape_id].set_field("Vertex Data", NifValue::Array(vec![first, second]));
        let mut report = ConvertFileReport::default();

        deduplicate_fo76_exact_vertices(&mut nif, &mut report);

        assert_eq!(
            value_u64(nif.blocks[shape_id].get_field("Num Vertices")),
            Some(2)
        );
        assert_eq!(
            value_array(nif.blocks[shape_id].get_field("Vertex Data")).len(),
            2
        );
        assert!(report.changes.is_empty());

        let vertex = test_vertex(
            [0.0, 0.0],
            [0.0, 0.0, 1.0],
            [1.0, 1.0, 1.0, 1.0],
            [1.0, 0.0, 0.0, 0.0],
        );
        let mut nif = NifFile::new("fo4");
        let skin_id = nif.add_block("NiSkinInstance", None);
        for _ in 0..2 {
            let shape_id = nif.add_block("BSTriShape", None);
            nif.blocks[shape_id].set_field("Skin", NifValue::Ref(skin_id as i32));
            nif.blocks[shape_id].set_field("Num Vertices", NifValue::UInt(2));
            nif.blocks[shape_id].set_field(
                "Vertex Data",
                NifValue::Array(vec![vertex.clone(), vertex.clone()]),
            );
        }
        let mut report = ConvertFileReport::default();

        deduplicate_fo76_exact_vertices(&mut nif, &mut report);

        for shape in nif
            .blocks
            .iter()
            .filter(|block| block.type_name == "BSTriShape")
        {
            assert_eq!(value_array(shape.get_field("Vertex Data")).len(), 2);
        }
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("skipped 2 shape(s) sharing a skin object"))
        );
    }

    #[test]
    fn procedural_lightning_refs_follow_conversion_block_removal() {
        let mut nif = NifFile::new("fo4");
        let dropped_id = nif.add_block("BSLightingShaderPropertyFloatController", None);
        let controller_id = nif.add_block("BSProceduralLightningController", None);
        let generation_id = nif.add_block("NiBlendBoolInterpolator", None);
        let arc_id = nif.add_block("NiBlendFloatInterpolator", None);
        nif.blocks[controller_id].set_field("Interpolator 1", NifValue::Ref(generation_id as i32));
        nif.blocks[controller_id].set_field("Interpolator 9", NifValue::Ref(arc_id as i32));

        remove_blocks(&mut nif, HashSet::from([dropped_id]));

        let controller = &nif.blocks[1];
        assert_eq!(field_ref(controller, "Interpolator 1"), Some(2));
        assert_eq!(field_ref(controller, "Interpolator 9"), Some(3));
        assert_eq!(nif.blocks[2].type_name, "NiBlendBoolInterpolator");
        assert_eq!(nif.blocks[3].type_name, "NiBlendFloatInterpolator");
    }

    #[test]
    fn float_controller_pruning_is_scoped_to_new_orphans() {
        let mut nif = NifFile::new("fo4");
        let root_id = nif.add_block("NiNode", None);
        let controller_id = nif.add_block("BSLightingShaderPropertyFloatController", None);
        let interpolator_id = nif.add_block("NiBlendFloatInterpolator", None);
        let detached_id = nif.add_block("NiStringExtraData", None);
        nif.header.footer_roots = vec![root_id as i32];
        nif.blocks[root_id].set_field("Controller", NifValue::Ref(controller_id as i32));
        nif.blocks[controller_id].set_field("Controlled Variable", NifValue::UInt(4));
        nif.blocks[controller_id].set_field("Interpolator", NifValue::Ref(interpolator_id as i32));
        nif.blocks[detached_id].set_field("Name", NifValue::String("detached".to_string()));

        let mut report = ConvertFileReport::default();
        fix_fo76_float_controllers(&mut nif, &mut report);

        assert!(nif.blocks.iter().all(|block| {
            block.type_name != "BSLightingShaderPropertyFloatController"
                && block.type_name != "NiBlendFloatInterpolator"
        }));
        assert!(nif.blocks.iter().any(|block| {
            block.type_name == "NiStringExtraData"
                && string_field(block, "Name").as_deref() == Some("detached")
        }));

        let mut nif = NifFile::new("fo4");
        let shape_id = nif.add_block("BSTriShape", None);
        let shader_id = nif.add_block("BSLightingShaderProperty", None);
        let controller_id = nif.add_block("BSLightingShaderPropertyFloatController", None);
        let interpolator_id = nif.add_block("NiBlendFloatInterpolator", None);
        nif.add_block("BSShaderTextureSet", None);

        nif.blocks[0].set_field("Num Children", NifValue::UInt(1));
        nif.blocks[0].set_field(
            "Children",
            NifValue::Array(vec![NifValue::Ref(shape_id as i32)]),
        );
        nif.blocks[shape_id].set_field("Shader Property", NifValue::Ref(shader_id as i32));
        nif.blocks[shader_id].set_field("Controller", NifValue::Ref(controller_id as i32));
        nif.blocks[controller_id].set_field("Next Controller", NifValue::Ref(-1));
        nif.blocks[controller_id].set_field("Interpolator", NifValue::Ref(interpolator_id as i32));
        nif.blocks[controller_id].set_field("Controlled Variable", NifValue::UInt(4));

        let mut report = ConvertFileReport::default();
        fix_fo76_float_controllers(&mut nif, &mut report);

        assert!(nif.blocks.iter().all(|block| {
            !matches!(
                block.type_name.as_str(),
                "BSLightingShaderPropertyFloatController" | "NiBlendFloatInterpolator"
            )
        }));
        assert!(
            nif.blocks
                .iter()
                .any(|block| block.type_name == "BSShaderTextureSet"),
            "a source-owned detached block must not be globally pruned"
        );
        let shader = nif
            .blocks
            .iter()
            .find(|block| block.type_name == "BSLightingShaderProperty")
            .expect("shader");
        assert_eq!(field_ref(shader, "Controller"), Some(-1));
    }

    #[test]
    fn inline_effect_luminance_survives_as_f4fs_extra_data() {
        let mut nif = NifFile::new("fo76");
        let shader_id = nif.add_block("BSEffectShaderProperty", None);
        let mut luminance = IndexMap::new();
        luminance.insert("Lum Emittance".to_string(), NifValue::Float(0.0));
        luminance.insert("Exposure Offset".to_string(), NifValue::Float(11.0));
        luminance.insert("Final Exposure Min".to_string(), NifValue::Float(1.0));
        luminance.insert(
            "Final Exposure Max".to_string(),
            NifValue::Float(0.1f32 as f64),
        );
        let mut spd = IndexMap::new();
        spd.insert("Luminance".to_string(), NifValue::Struct(luminance));
        nif.blocks[shader_id].set_field("Shader Property Data", NifValue::Struct(spd));
        let mut report = ConvertFileReport::default();

        flatten_fo76_effect_shader(&mut nif, &mut report);

        let shader = &nif.blocks[shader_id];
        assert!(shader.get_field("Shader Property Data").is_none());
        let extra_ids = ref_array(shader.get_field("Extra Data List"));
        assert_eq!(extra_ids.len(), 1);
        assert_eq!(value_u64(shader.get_field("Num Extra Data List")), Some(1));
        let extra = &nif.blocks[extra_ids[0] as usize];
        assert_eq!(extra.type_name, "NiStringExtraData");
        assert_eq!(
            string_field(extra, "Name").as_deref(),
            Some("F4FS_EffectExposure")
        );
        assert_eq!(
            string_field(extra, "String Data").as_deref(),
            Some("11 1 0.1")
        );
    }

    fn fo76_luminance(lum: f64, offset: f64, min: f64, max: f64) -> NifValue {
        let mut luminance = IndexMap::new();
        luminance.insert("Lum Emittance".to_string(), NifValue::Float(lum));
        luminance.insert("Exposure Offset".to_string(), NifValue::Float(offset));
        luminance.insert("Final Exposure Min".to_string(), NifValue::Float(min));
        luminance.insert("Final Exposure Max".to_string(), NifValue::Float(max));
        NifValue::Struct(luminance)
    }

    fn single_string_extra(nif: &NifFile, shader_id: usize) -> (Option<String>, Option<String>) {
        let shader = &nif.blocks[shader_id];
        let extra_ids = ref_array(shader.get_field("Extra Data List"));
        assert_eq!(extra_ids.len(), 1);
        assert_eq!(value_u64(shader.get_field("Num Extra Data List")), Some(1));
        let extra = &nif.blocks[extra_ids[0] as usize];
        assert_eq!(extra.type_name, "NiStringExtraData");
        (
            string_field(extra, "Name"),
            string_field(extra, "String Data"),
        )
    }

    #[test]
    fn inline_lighting_luminance_survives_as_f4fs_extra_data() {
        let mut nif = NifFile::new("fo76");
        let shader_id = nif.add_block("BSLightingShaderProperty", None);
        let mut spd = IndexMap::new();
        spd.insert(
            "Luminance".to_string(),
            fo76_luminance(250.0, 13.5, 2.0, 3.0),
        );
        nif.blocks[shader_id].set_field("Shader Property Data", NifValue::Struct(spd));
        let mut report = ConvertFileReport::default();

        flatten_fo76_lighting_shader(&mut nif, &mut report);

        assert!(
            nif.blocks[shader_id]
                .get_field("Shader Property Data")
                .is_none()
        );
        let (name, data) = single_string_extra(&nif, shader_id);
        assert_eq!(name.as_deref(), Some("F4FS_LightingExposure"));
        assert_eq!(data.as_deref(), Some("250 13.5 2 3"));
    }

    #[test]
    fn native_inline_effect_textures_follow_the_fo76_relocation_plan() {
        let mut nif = NifFile::new("fo76");
        let gray = r"textures\Effects\Gradients\LeavesBrown.dds";
        let normal = r"textures\Effects\BitsSmall01Anim_N.dds";
        let diffuse = r"Effects\BitsSmall01Anim.dds";
        let cube = r"Textures\Shared\Cubemaps\mipblur_DefaultOutside1.dds";
        let fields: IndexMap<_, _> = [
            ("Source Texture", diffuse), ("Greyscale Texture", gray),
            ("Normal Texture", normal), ("Env Map Texture", cube),
        ].into_iter().map(|(k, v)| (k.into(), NifValue::String(v.into()))).collect();
        let source = nif.add_block("BSEffectShaderProperty", None);
        nif.blocks[source].set_field("Shader Property Data", NifValue::Struct(fields.clone()));
        let refs = nif.referenced_asset_paths();
        assert!(refs.textures.contains(&"textures/effects/gradients/leavesbrown.dds".to_string()));
        assert!(refs.textures.contains(&"textures/effects/bitssmall01anim_n.dds".to_string()));
        let mut converted = NifFile::new("fo4");
        let embedded = converted.add_block("BSEffectShaderProperty", Some(fields.clone()));
        let external = converted.add_block("BSEffectShaderProperty", Some(fields));
        converted.blocks[external].set_field("Name", NifValue::String(r"Materials\Test.bgem".into()));
        let options = ConvertFileOptions {
            keep_fo76_materials: true,
            asset_prefix: Some("FO76".into()),
            asset_namespace_paths: [gray, normal, cube].map(|path| path.replace('\\', "/").to_lowercase()).into_iter().collect(),
            ..Default::default()
        };
        normalize_inline_texture_paths(&mut converted, "fo76", &options, &mut Default::default());
        let shader = &converted.blocks[embedded];
        assert_eq!(string_field(shader, "Greyscale Texture").as_deref(), Some(r"textures\FO76\Effects\Gradients\LeavesBrown.dds"));
        assert_eq!(string_field(shader, "Normal Texture").as_deref(), Some(r"textures\FO76\Effects\BitsSmall01Anim_N.dds"));
        assert_eq!(string_field(shader, "Source Texture").as_deref(), Some(diffuse));
        assert_eq!(string_field(shader, "Env Map Texture").as_deref(), Some(cube));
        assert_eq!(string_field(&converted.blocks[external], "Greyscale Texture").as_deref(), Some(gray));
    }

    #[test]
    fn skyrim_effect_textures_follow_the_relocation_plan() {
        let cloud = r"textures\dlc01\sky\SoulCairnCloudSheet01.dds";
        let lut = r"textures\sky\SkyrimCloudLUT.dds";
        let mut nif = NifFile::new("fo4");
        let shader = nif.add_block("BSEffectShaderProperty", None);
        nif.blocks[shader].set_field("Source Texture", NifValue::String(cloud.into()));
        nif.blocks[shader].set_field("Greyscale Texture", NifValue::String(lut.into()));
        let options = ConvertFileOptions {
            asset_prefix: Some("Skyrim".into()),
            asset_namespace_paths: HashSet::from([cloud.replace('\\', "/").to_lowercase()]),
            ..Default::default()
        };
        normalize_inline_texture_paths(&mut nif, "skyrimse", &options, &mut Default::default());
        assert_eq!(string_field(&nif.blocks[shader], "Source Texture").as_deref(), Some(r"textures\Skyrim\dlc01\sky\SoulCairnCloudSheet01.dds"));
        assert_eq!(string_field(&nif.blocks[shader], "Greyscale Texture").as_deref(), Some(lut));
    }

    #[test]
    fn inline_texture_paths_and_external_emit_bsx_are_fo4_normalized() {
        let mut nif = NifFile::new("fo4");
        let root_id = nif.add_block("NiNode", None);
        let bsx_id = nif.add_block("BSXFlags", None);
        let shader_id = nif.add_block("BSEffectShaderProperty", None);
        nif.header.footer_roots = vec![root_id as i32];
        nif.blocks[root_id].set_field(
            "Extra Data List",
            NifValue::Array(vec![NifValue::Ref(bsx_id as i32)]),
        );
        nif.blocks[bsx_id].set_field("Name", NifValue::String("BSX".to_string()));
        nif.blocks[bsx_id].set_field("Integer Data", NifValue::UInt(2049));
        nif.blocks[shader_id].set_field(
            "Name",
            NifValue::String("materials/effects/test.bgem".to_string()),
        );
        nif.blocks[shader_id].set_field(
            "Source Texture",
            NifValue::String("Shared/Black01_d.dds".to_string()),
        );
        nif.blocks[shader_id].set_field("Shader Flags 1", NifValue::UInt(SLSF1_EXTERNAL_EMITTANCE));
        nif.add_block("BSEffectShaderPropertyFloatController", None);

        let mut report = ConvertFileReport::default();
        normalize_inline_texture_paths(&mut nif, "fo76", &Default::default(), &mut report);
        normalize_fo76_bsx_contract(&mut nif, &mut report);

        assert_eq!(
            string_field(&nif.blocks[shader_id], "Source Texture").as_deref(),
            Some(r"textures\Shared\Black01_d.dds")
        );
        assert_eq!(
            string_field(&nif.blocks[shader_id], "Name").as_deref(),
            Some("materials/effects/test.bgem")
        );
        assert_eq!(
            value_u64(nif.blocks[bsx_id].get_field("Integer Data")),
            Some(2049 | BSX_EXTERNAL_EMIT_FLAG)
        );
    }

    #[test]
    fn vertex_color_flags_and_animation_metadata_are_target_derived() {
        let mut nif = NifFile::new("fo4");
        let root_id = nif.add_block("NiNode", None);
        let manager_id = nif.add_block("NiControllerManager", None);
        let multitarget_id = nif.add_block("NiMultiTargetTransformController", None);
        let sequence_id = nif.add_block("NiControllerSequence", None);
        let palette_id = nif.add_block("NiDefaultAVObjectPalette", None);
        let second_target_id = nif.add_block("NiNode", None);
        let first_target_id = nif.add_block("BSTriShape", None);
        let shader_id = nif.add_block("BSEffectShaderProperty", None);
        nif.header.footer_roots = vec![root_id as i32];
        nif.blocks[root_id].set_field("Name", NifValue::String("Root".to_string()));
        nif.blocks[root_id].set_field("Controller", NifValue::Ref(manager_id as i32));
        nif.blocks[root_id].set_field(
            "Children",
            NifValue::Array(vec![
                NifValue::Ref(second_target_id as i32),
                NifValue::Ref(first_target_id as i32),
            ]),
        );
        nif.blocks[manager_id].set_field("Target", NifValue::Ref(-1));
        nif.blocks[manager_id].set_field("Next Controller", NifValue::Ref(multitarget_id as i32));
        nif.blocks[manager_id].set_field(
            "Controller Sequences",
            NifValue::Array(vec![NifValue::Ref(sequence_id as i32)]),
        );
        nif.blocks[manager_id].set_field("Object Palette", NifValue::Ref(palette_id as i32));
        nif.blocks[second_target_id].set_field("Name", NifValue::String("Second".to_string()));
        nif.blocks[first_target_id].set_field("Name", NifValue::String("First".to_string()));
        nif.blocks[first_target_id].set_field("Shader Property", NifValue::Ref(shader_id as i32));
        nif.blocks[first_target_id].set_field(
            "Vertex Desc",
            NifValue::UInt((VF_VERTEX_COLORS as u64) << 44),
        );
        nif.blocks[shader_id].set_field("Shader Flags 2", NifValue::UInt(0));
        let controlled = |name: &str| {
            NifValue::Struct(IndexMap::from([(
                "Node Name".to_string(),
                NifValue::String(name.to_string()),
            )]))
        };
        nif.blocks[sequence_id].set_field(
            "Controlled Blocks",
            NifValue::Array(vec![
                controlled("First"),
                controlled("Second"),
                controlled("Missing"),
            ]),
        );
        nif.blocks[sequence_id].set_field("Accum Root Name", NifValue::String("Wrong".to_string()));

        let mut report = ConvertFileReport::default();
        normalize_fo76_animation_contract(&mut nif, &mut report);
        normalize_fo76_vertex_color_shader_flags(&mut nif, &mut report);

        assert_eq!(
            field_ref(&nif.blocks[manager_id], "Target"),
            Some(root_id as i32)
        );
        assert_eq!(
            string_field(&nif.blocks[sequence_id], "Accum Root Name").as_deref(),
            Some("Root")
        );
        let entries = value_array(nif.blocks[sequence_id].get_field("Controlled Blocks"));
        assert_eq!(entries.len(), 2);
        let names = HashMap::from([
            ("Second".to_string(), second_target_id),
            ("First".to_string(), first_target_id),
        ]);
        assert_eq!(
            fo76_controlled_block_target(&entries[0], &names),
            Some(second_target_id)
        );
        assert_eq!(
            fo76_controlled_block_target(&entries[1], &names),
            Some(first_target_id)
        );
        assert_eq!(
            field_ref(&nif.blocks[sequence_id], "Manager"),
            Some(manager_id as i32)
        );
        assert_eq!(
            ref_array(nif.blocks[multitarget_id].get_field("Extra Targets")),
            vec![second_target_id as i32, first_target_id as i32]
        );
        let palette_objects = value_array(nif.blocks[palette_id].get_field("Objs"));
        assert_eq!(palette_objects.len(), 2);
        let NifValue::Struct(first_palette_entry) = &palette_objects[0] else {
            panic!("palette entry must be a struct");
        };
        assert_eq!(
            value_ref(first_palette_entry.get("AV Object")),
            Some(second_target_id as i32)
        );
        assert_eq!(
            value_u64(nif.blocks[shader_id].get_field("Shader Flags 2")).unwrap_or_default()
                & u64::from(SLSF2_VERTEX_COLORS),
            u64::from(SLSF2_VERTEX_COLORS)
        );
    }

    #[test]
    fn collision_intent_from_layer_motion_and_role() {
        // An ANIMSTATIC (layer 2) body (an animated door or shutter) must convert to a keyframed body so FO4 plays the NIF's
        // Open/Close sequence.
        assert_eq!(
            body_motion_type_for_layer(2),
            BodyMotionType::Keyframed,
            "ANIMSTATIC door body must be keyframed"
        );
        assert_eq!(body_motion_type_for_layer(1), BodyMotionType::Static);
        assert_eq!(body_motion_type_for_layer(4), BodyMotionType::Static);

        // FO76 collision with layer 4 plus motionType=KEYFRAMED: layer 4 alone is not enough to call it dynamic clutter; the
        // source motion type must stay keyframed.
        let metadata = SourceBodyMetadata {
            collision_filter_info: None,
            motion_type: Some(1), // hknpMotionType::KEYFRAMED
            has_ref_mass_distribution: true,
            ..SourceBodyMetadata::default()
        };

        assert_eq!(
            body_motion_type_for_source(metadata, FO4_CLUTTER_LAYER),
            BodyMotionType::Keyframed
        );

        let mut nif = NifFile::new("fo76");
        let prn_id = nif.add_block("NiStringExtraData", None);
        nif.blocks[prn_id].set_field("Name", NifValue::String("Prn".to_string()));
        nif.blocks[prn_id].set_field("String Data", NifValue::String("WEAPON".to_string()));

        assert!(nif_collision_intent(&nif).is_weapon_model);
    }

    #[test]
    fn fo76_weapon_meshes_become_dynamic_without_source_motion_or_bsx() {
        // FO76 weapons authored STATIC (BSX 130) or KEYFRAMED (BSX 138) ship with no mass and no BSX Dynamic.
        let intent = NifCollisionIntent {
            bsx_flags: 130,
            has_dynamic_bsx: false,
            has_complex_bsx: false,
            is_ground_object: false,
            is_weapon_model: true,
        };
        for motion_type in [Some(0), Some(1), None] {
            let metadata = SourceBodyMetadata {
                motion_type,
                layer: Some(5),
                ..SourceBodyMetadata::default()
            };
            assert!(
                source_body_is_dynamic_for_nif(metadata, intent, None),
                "weapon body with motion type {motion_type:?} must be dynamic"
            );
        }

        let mut part = NifFile::new("fo76");
        part.path = Some(PathBuf::from(
            "extracted\\fo76\\meshes\\weapons\\gaussshotgun\\gaussshotgunreceiver.nif",
        ));
        assert!(nif_collision_intent(&part).is_weapon_model);
        part.path = Some(PathBuf::from(
            "extracted\\fo76\\meshes\\ATX\\weapons\\circuitbreaker\\10mmsuppressor_circuitbreaker.nif",
        ));
        assert!(nif_collision_intent(&part).is_weapon_model);
        part.path = Some(PathBuf::from(
            "extracted\\fo76\\meshes\\setdressing\\weapons\\rack.nif",
        ));
        assert!(!nif_collision_intent(&part).is_weapon_model);
    }

    #[test]
    fn dynamic_promotion_requires_loose_item_role() {
        let metadata = SourceBodyMetadata {
            collision_filter_info: None,
            motion_type: Some(1), // hknpMotionType::KEYFRAMED
            has_ref_mass_distribution: true,
            ..SourceBodyMetadata::default()
        };
        let intent = NifCollisionIntent {
            bsx_flags: BSX_DYNAMIC_FLAG | BSX_COMPLEX_FLAG,
            has_dynamic_bsx: true,
            has_complex_bsx: true,
            is_ground_object: false,
            is_weapon_model: false,
        };
        let body = ExtractedCollisionBody {
            body_id: 1,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![havok_native::collision::PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                triangles: vec![[0, 1, 2]],
            }],
            layer: Some(FO4_CLUTTER_LAYER),
            material_crc: None,
            is_dynamic: true,
        };

        assert!(
            !source_body_is_dynamic_for_nif(metadata, intent, Some(&body)),
            "keyframed refmass bodies must not be re-promoted by the single-convex fallback"
        );

        let metadata = SourceBodyMetadata {
            collision_filter_info: None,
            motion_type: Some(2), // hknpMotionType::DYNAMIC
            has_ref_mass_distribution: true,
            ..SourceBodyMetadata::default()
        };
        let intent = NifCollisionIntent {
            bsx_flags: BSX_DYNAMIC_FLAG,
            has_dynamic_bsx: true,
            has_complex_bsx: false,
            is_ground_object: false,
            is_weapon_model: false,
        };
        let body = ExtractedCollisionBody {
            body_id: 0,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![
                havok_native::collision::PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                    triangles: vec![[0, 1, 2]],
                },
                havok_native::collision::PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: vec![[0.0, 0.0, 1.0], [1.0, 0.0, 1.0], [0.0, 1.0, 1.0]],
                    triangles: vec![[0, 1, 2]],
                },
            ],
            layer: Some(FO4_CLUTTER_LAYER),
            material_crc: None,
            is_dynamic: true,
        };

        assert!(
            !source_body_is_dynamic_for_nif(metadata, intent, Some(&body)),
            "WhitespringLamp03Off-style non-complex compounds must not become FO4 DynamicCompound shapes"
        );
        assert!(
            source_body_is_dynamic_for_nif(
                metadata,
                NifCollisionIntent {
                    is_weapon_model: true,
                    ..intent
                },
                Some(&body),
            ),
            "Prn=WEAPON compounds must remain dynamic loose clutter"
        );

        let metadata = SourceBodyMetadata {
            collision_filter_info: None,
            motion_type: Some(2), // hknpMotionType::DYNAMIC
            has_ref_mass_distribution: true,
            ..SourceBodyMetadata::default()
        };
        let intent = NifCollisionIntent {
            bsx_flags: BSX_DYNAMIC_FLAG,
            has_dynamic_bsx: true,
            has_complex_bsx: false,
            is_ground_object: true,
            is_weapon_model: false,
        };
        let body = ExtractedCollisionBody {
            body_id: 0,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![
                havok_native::collision::PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                    triangles: vec![[0, 1, 2]],
                },
                havok_native::collision::PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: vec![[0.0, 0.0, 1.0], [1.0, 0.0, 1.0], [0.0, 1.0, 1.0]],
                    triangles: vec![[0, 1, 2]],
                },
            ],
            layer: Some(FO4_CLUTTER_LAYER),
            material_crc: None,
            is_dynamic: true,
        };

        assert!(
            source_body_is_dynamic_for_nif(metadata, intent, Some(&body)),
            "GO_Ultra_Helmet-style ground objects must stay dynamic loose clutter"
        );

        let metadata = SourceBodyMetadata {
            layer: Some(FO4_CLUTTER_LAYER),
            motion_type: Some(0), // hknpMotionType::STATIC
            has_ref_mass_distribution: false,
            ..SourceBodyMetadata::default()
        };
        let intent = NifCollisionIntent {
            bsx_flags: BSX_HAVOK_FLAG | BSX_ARTICULATED_FLAG,
            has_dynamic_bsx: false,
            has_complex_bsx: false,
            is_ground_object: true,
            is_weapon_model: false,
        };
        let body = ExtractedCollisionBody {
            body_id: 0,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![havok_native::collision::PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                triangles: vec![[0, 1, 2]],
            }],
            layer: Some(FO4_CLUTTER_LAYER),
            material_crc: None,
            is_dynamic: false,
        };

        assert!(
            source_body_is_dynamic_for_nif(metadata, intent, Some(&body)),
            "clutter-layer ground objects must be loose clutter even when the source BSX omits Dynamic"
        );

        let metadata = SourceBodyMetadata {
            layer: Some(FO4_STATIC_LAYER),
            motion_type: Some(0), // hknpMotionType::STATIC
            has_ref_mass_distribution: false,
            ..SourceBodyMetadata::default()
        };
        let intent = NifCollisionIntent {
            bsx_flags: BSX_HAVOK_FLAG | BSX_ARTICULATED_FLAG,
            has_dynamic_bsx: false,
            has_complex_bsx: false,
            is_ground_object: true,
            is_weapon_model: false,
        };
        let body = ExtractedCollisionBody {
            body_id: 0,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![havok_native::collision::PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                triangles: vec![[0, 1, 2]],
            }],
            layer: Some(FO4_STATIC_LAYER),
            material_crc: None,
            is_dynamic: false,
        };

        assert!(
            source_body_is_dynamic_for_nif(metadata, intent, Some(&body)),
            "Vulcan-torso-style layer-1 ground objects must be loose clutter too"
        );

        let metadata = SourceBodyMetadata {
            layer: Some(8),
            motion_type: Some(0), // hknpMotionType::STATIC
            has_ref_mass_distribution: false,
            ..SourceBodyMetadata::default()
        };
        let intent = NifCollisionIntent {
            bsx_flags: BSX_HAVOK_FLAG | BSX_ARTICULATED_FLAG,
            has_dynamic_bsx: false,
            has_complex_bsx: false,
            is_ground_object: true,
            is_weapon_model: false,
        };
        let body = ExtractedCollisionBody {
            body_id: 0,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![havok_native::collision::PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                triangles: vec![[0, 1, 2]],
            }],
            layer: Some(8),
            material_crc: None,
            is_dynamic: false,
        };

        assert!(
            !source_body_is_dynamic_for_nif(metadata, intent, Some(&body)),
            "ground objects on layers outside STATIC/CLUTTER must keep source behaviour"
        );

        let metadata = SourceBodyMetadata {
            collision_filter_info: None,
            motion_type: Some(2), // hknpMotionType::DYNAMIC
            has_ref_mass_distribution: true,
            ..SourceBodyMetadata::default()
        };
        let intent = NifCollisionIntent {
            bsx_flags: BSX_DYNAMIC_FLAG,
            has_dynamic_bsx: true,
            has_complex_bsx: false,
            is_ground_object: false,
            is_weapon_model: false,
        };
        let body = ExtractedCollisionBody {
            body_id: 0,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![havok_native::collision::PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                triangles: vec![[0, 1, 2]],
            }],
            layer: Some(FO4_CLUTTER_LAYER),
            material_crc: None,
            is_dynamic: true,
        };

        assert!(
            source_body_is_dynamic_for_nif(metadata, intent, Some(&body)),
            "GaussPistolReceiverDummy-style single convex bodies must remain dynamic"
        );

        assert_eq!(resolve_aabb_fallback_layer(Some(19), true, true), 19);
        assert_eq!(
            resolve_aabb_fallback_layer(Some(FO4_CLUTTER_LAYER), false, true),
            FO4_STATIC_LAYER
        );
        assert_eq!(
            resolve_aabb_fallback_layer(Some(FO4_CLUTTER_LAYER), false, false),
            FO4_STATIC_LAYER
        );
        assert_eq!(
            resolve_aabb_fallback_layer(Some(19), true, false),
            FO4_CLUTTER_LAYER
        );
    }

    #[test]
    fn bsx_contract_tracks_live_collision_and_ragdoll() {
        let mut nif = NifFile::default();
        let mut bsx = NifBlock::new(0, "BSXFlags");
        bsx.set_field("Integer Data", NifValue::UInt(202));
        nif.blocks.push(bsx);

        let mut report = ConvertFileReport::default();
        reconcile_havok_bsx_flags(&mut nif, &mut report);

        assert_eq!(
            value_u64(nif.blocks[0].get_field("Integer Data")),
            Some(200)
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("Havok/BSX: cleared stale Havok flag"))
        );

        let mut nif = NifFile::default();
        let mut root = NifBlock::new(0, "NiNode");
        root.set_field("Collision Object", NifValue::Ref(2));
        let mut bsx = NifBlock::new(1, "BSXFlags");
        bsx.set_field("Integer Data", NifValue::UInt(202));
        let collision = NifBlock::new(2, "bhkNPCollisionObject");
        nif.blocks.push(root);
        nif.blocks.push(bsx);
        nif.blocks.push(collision);

        let mut report = ConvertFileReport::default();
        reconcile_havok_bsx_flags(&mut nif, &mut report);

        assert_eq!(
            value_u64(nif.blocks[1].get_field("Integer Data")),
            Some(202)
        );
        assert!(report.warnings.is_empty());

        // 198 = Havok | Ragdoll | Dynamic | Articulated, what all 29 vanilla FO4
        // actor skeletons and all 65 FO76 source skeletons author.
        let mut nif = fo4_actor_skeleton(198, true);
        let mut report = ConvertFileReport::default();
        normalize_fo76_bsx_contract(&mut nif, &mut report);
        assert_eq!(
            value_u64(nif.blocks[1].get_field("Integer Data")),
            Some(198),
            "bhkRagdollSystem must satisfy the ragdoll contract; dropping to 194 \
             strips the flag from every converted creature skeleton"
        );

        let mut nif = fo4_actor_skeleton(194, true);
        let mut report = ConvertFileReport::default();
        normalize_fo76_bsx_contract(&mut nif, &mut report);
        assert_eq!(
            value_u64(nif.blocks[1].get_field("Integer Data")),
            Some(198)
        );

        let mut nif = fo4_actor_skeleton(70, false);
        let mut report = ConvertFileReport::default();
        normalize_fo76_bsx_contract(&mut nif, &mut report);
        assert_eq!(value_u64(nif.blocks[1].get_field("Integer Data")), Some(70));
    }

    fn fo4_actor_skeleton(bsx_flags: u64, with_ragdoll_system: bool) -> NifFile {
        let mut nif = NifFile::default();
        let mut root = NifBlock::new(0, "NiNode");
        root.set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(1)]));
        root.set_field("Num Extra Data List", NifValue::UInt(1));
        root.set_field("Children", NifValue::Array(vec![NifValue::Ref(3)]));
        let mut bsx = NifBlock::new(1, "BSXFlags");
        bsx.set_field("Integer Data", NifValue::UInt(bsx_flags));
        let bound = NifBlock::new(2, "BSBound");
        let mut bone = NifBlock::new(3, "NiNode");
        bone.set_field("Collision Object", NifValue::Ref(4));
        let collision = NifBlock::new(4, "bhkNPCollisionObject");
        nif.blocks.push(root);
        nif.blocks.push(bsx);
        nif.blocks.push(bound);
        nif.blocks.push(bone);
        nif.blocks.push(collision);
        if with_ragdoll_system {
            nif.blocks.push(NifBlock::new(5, "bhkRagdollSystem"));
        }
        nif
    }

    fn local_body_layer_and_motion(nif: &NifFile, node: &str) -> (u64, u64) {
        let parent = find_node_by_name_and_type(nif, node, "NiNode").expect("animated node");
        let collision_id = field_ref(&nif.blocks[parent], "Collision Object").expect("collision") as usize;
        let blob = collision_physics_blob(nif, &nif.blocks[collision_id]).expect("blob");
        let summary: serde_json::Value =
            serde_json::from_str(&havok_native::api::havok_collision_summary(&blob).unwrap()).unwrap();
        (summary["bodies"][0]["layer"].as_u64().unwrap(), summary["bodies"][0]["motion_id"].as_u64().unwrap())
    }

    fn legacy_gate_leaf_nif(layer: u64) -> NifFile {
        let mut nif = NifFile::new("fo4");
        let parent = nif.add_block("NiNode", None);
        nif.blocks[parent].set_field("Name", NifValue::String("gate".to_string()));
        let shape = nif.add_block("bhkSphereShape", None);
        nif.blocks[shape].set_field("Radius", NifValue::Float(7.0));
        let body = nif.add_block("bhkRigidBody", None);
        nif.blocks[body].set_field("Shape", NifValue::Ref(shape as i32));
        nif.blocks[body].set_field(
            "Rigid Body Info:550_660",
            NifValue::Struct(IndexMap::from([
                (
                    "Havok Filter".to_string(),
                    NifValue::Struct(IndexMap::from([("Layer:FO".to_string(), NifValue::UInt(layer))])),
                ),
                ("Motion System".to_string(), NifValue::UInt(6)),
                ("Mass".to_string(), NifValue::Float(0.0)),
            ])),
        );
        let collision = nif.add_block("bhkCollisionObject", None);
        nif.blocks[collision].set_field("Target", NifValue::Ref(parent as i32));
        nif.blocks[collision].set_field("Body", NifValue::Ref(body as i32));
        nif.blocks[parent].set_field("Collision Object", NifValue::Ref(collision as i32));
        nif
    }

    fn legacy_phantom_nif(layer: u64) -> NifFile {
        let mut nif = NifFile::new("fo4");
        let parent = nif.add_block("NiNode", None);
        nif.blocks[parent].set_field("Name", NifValue::String("trigger".to_string()));
        let shape = nif.add_block("bhkBoxShape", None);
        nif.blocks[shape].set_field("Dimensions", NifValue::Struct(IndexMap::from([("x".to_string(), NifValue::Float(3.0)), ("y".to_string(), NifValue::Float(1.0)), ("z".to_string(), NifValue::Float(1.0))])));
        let phantom = nif.add_block("bhkSimpleShapePhantom", None);
        nif.blocks[phantom].set_field("Shape", NifValue::Ref(shape as i32));
        nif.blocks[phantom].set_field("Havok Filter", NifValue::Struct(IndexMap::from([("Layer:FO".to_string(), NifValue::UInt(layer))])));
        let collision = nif.add_block("bhkSPCollisionObject", None);
        nif.blocks[collision].set_field("Target", NifValue::Ref(parent as i32));
        nif.blocks[collision].set_field("Body", NifValue::Ref(phantom as i32));
        nif.blocks[parent].set_field("Collision Object", NifValue::Ref(collision as i32));
        nif
    }

    #[test]
    fn legacy_trigger_phantom_becomes_a_vanilla_fo4_trigger_body() {
        let mut trap = legacy_phantom_nif(12);
        regenerate_fo4_collision(&mut trap, "fo3", &mut ConvertFileReport::default());
        let parent = find_node_by_name_and_type(&trap, "trigger", "NiNode").unwrap();
        let collision = field_ref(&trap.blocks[parent], "Collision Object").expect("trigger body") as usize;
        let blob = collision_physics_blob(&trap, &trap.blocks[collision]).unwrap();
        let summary: serde_json::Value = serde_json::from_str(&havok_native::api::havok_collision_summary(&blob).unwrap()).unwrap();
        let body = &summary["bodies"][0];
        assert_eq!((&body["layer"], &body["flags"], &body["material_flags"], &body["material_trigger_type"]), (&12.into(), &16.into(), &(1 << 21).into(), &2.into()));
        assert!(trap.find_blocks("bhkSimpleShapePhantom").is_empty());

        // A phantom on a physical layer is no trigger volume, and stays for the strip.
        let mut scene = legacy_phantom_nif(4);
        regenerate_fo4_collision(&mut scene, "fo3", &mut ConvertFileReport::default());
        assert_eq!(scene.find_blocks("bhkSimpleShapePhantom").len(), 1);
    }

    #[test]
    fn legacy_sequenced_keyframed_leaf_off_animstatic_regenerates_keyframed() {
        let mut unsequenced = legacy_gate_leaf_nif(28);
        regenerate_fo4_collision(&mut unsequenced, "fnv", &mut ConvertFileReport::default());
        assert_ne!(local_body_layer_and_motion(&unsequenced, "gate").0, 2, "no sequence moves it");

        let mut gate = legacy_gate_leaf_nif(28);
        let sequence = gate.add_block("NiControllerSequence", None);
        gate.blocks[sequence].set_field(
            "Controlled Blocks",
            NifValue::Array(vec![NifValue::Struct(IndexMap::from([(
                "Node Name".to_string(),
                NifValue::String("gate".to_string()),
            )]))]),
        );
        regenerate_fo4_collision(&mut gate, "fnv", &mut ConvertFileReport::default());
        assert_eq!(local_body_layer_and_motion(&gate, "gate"), (2, 0), "the leaf must ride its NiNode");
    }

    fn set_body_layer(nif: &mut NifFile, key: &str, layer: u64) {
        let body = nif.find_blocks("bhkRigidBody")[0];
        nif.blocks[body].set_field(
            "Havok Filter",
            NifValue::Struct(IndexMap::from([(key.to_string(), NifValue::UInt(layer))])),
        );
    }

    #[test]
    fn legacy_noncollidable_plants_stay_passable() {
        // A massless NONCOLLIDABLE MOPP mesh, which FO4 would block on whatever its layer.
        let mut plant = fnv_packed_strips_nif("bhkRigidBody", [0.0; 4]);
        set_body_layer(&mut plant, "Layer:FO", 15);
        regenerate_fo4_collision(&mut plant, "fnv", &mut ConvertFileReport::default());
        assert_eq!(summary_bodies(&plant)[0]["layer"], 15);
        let summary = havok_native::api::havok_collision_summary(&physics_blob(&plant)).unwrap();
        assert!(
            summary.contains("hknpConvexPolytopeShape") && !summary.contains("hknpCompressedMeshShape"),
            "{summary}"
        );

        // No source decode, so the visible-mesh box goes on the plant's layer, not STATIC.
        let mut nirnroot = legacy_ni_tri_strips_nif(70.0);
        set_body_layer(&mut nirnroot, "Layer:OB", 15);
        regenerate_fo4_collision(&mut nirnroot, "oblivion", &mut ConvertFileReport::default());
        assert_eq!(summary_bodies(&nirnroot)[0]["layer"], 15);

        // Rocks and trees stay solid; FO3/FNV AVOIDBOX (FO4 STAIRHELPER) and Oblivion STAIRS fall back to STATIC.
        for (key, layer, expected) in [("Layer:FO", 1, 1), ("Layer:FO", 9, 9), ("Layer:FO", 31, 1), ("Layer:OB", 19, 1)] {
            let mut rock = fnv_packed_strips_nif("bhkRigidBody", [0.0; 4]);
            set_body_layer(&mut rock, key, layer);
            regenerate_fo4_collision(&mut rock, "fnv", &mut ConvertFileReport::default());
            assert_eq!(summary_bodies(&rock)[0]["layer"], expected, "{key} {layer}");
        }
    }

    const FO4_METAL_STAIRS: u32 = 0xC0EB_623D;

    fn summary_bodies(nif: &NifFile) -> Vec<serde_json::Value> {
        nif.find_blocks("bhkPhysicsSystem")
            .into_iter()
            .flat_map(|physics| {
                let blob = crate::cloth::byte_array_to_bytes(nif.blocks[physics].get_field("Binary Data").unwrap()).unwrap();
                let summary: serde_json::Value =
                    serde_json::from_str(&havok_native::api::havok_collision_summary(&blob).unwrap()).unwrap();
                summary["bodies"].as_array().cloned().unwrap_or_default()
            })
            .collect()
    }

    #[test]
    fn legacy_stairs_material_survives_the_fo4_rebuild() {
        let sub_shapes = |material: u64| {
            NifValue::Array(vec![NifValue::Struct(IndexMap::from([
                ("Num Vertices".to_string(), NifValue::UInt(4)),
                (
                    "Material".to_string(),
                    NifValue::Struct(IndexMap::from([("Material:FO".to_string(), NifValue::UInt(material))])),
                ),
            ]))])
        };
        let mut stairs = fnv_packed_strips_nif("bhkRigidBody", [0.0; 4]);
        stairs.blocks[5].set_field("Sub Shapes", sub_shapes(81));
        let mut report = ConvertFileReport::default();
        regenerate_fo4_collision(&mut stairs, "fnv", &mut report);
        let bodies = summary_bodies(&stairs);
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["material_crc"], FO4_METAL_STAIRS);
        assert_eq!(bodies[0]["layer"], 1);
        assert!(report.legacy_source_stairs && !report.legacy_stairs_missing, "{:?}", report.warnings);

        // FO_HAV_MAT_HEAVY_STONE: Material_Stone, never the builder's metal default.
        let mut plain = fnv_packed_strips_nif("bhkRigidBody", [0.0; 4]);
        plain.blocks[5].set_field("Sub Shapes", sub_shapes(10));
        let mut plain_report = ConvertFileReport::default();
        regenerate_fo4_collision(&mut plain, "fnv", &mut plain_report);
        assert_eq!(summary_bodies(&plain)[0]["material_crc"], 0xDF02_F237_u32);
        assert!(!plain_report.legacy_source_stairs);
    }

    /// A legacy rock: `bhkNiTriStripsShape` over a tetrahedron spanning 70 game units, beside a
    /// visible mesh spanning `visible_extent`.
    fn legacy_ni_tri_strips_nif(visible_extent: f32) -> NifFile {
        let tetrahedron = |extent: f32| {
            [[0.0, 0.0, 0.0], [extent, 0.0, 0.0], [0.0, extent, 0.0], [0.0, 0.0, extent]]
        };
        let mut nif = fnv_packed_strips_nif("bhkRigidBody", [0.0; 4]);
        nif.blocks.truncate(3);
        nif.blocks[0].set_field("Children", NifValue::Array(vec![NifValue::Ref(5)]));
        let mut shape = NifBlock::new(3, "bhkNiTriStripsShape");
        shape.set_field("Scale", NifValue::Vec4([1.0, 1.0, 1.0, 0.0]));
        shape.set_field("Strips Data", NifValue::Array(vec![NifValue::Ref(4)]));
        let mut data = NifBlock::new(4, "NiTriStripsData");
        data.set_field("Vertices", NifValue::Array(tetrahedron(70.0).map(NifValue::Vec3).to_vec()));
        data.set_field(
            "Points",
            NifValue::Array(vec![NifValue::Array([0, 1, 2, 3, 0, 1].map(NifValue::UInt).to_vec())]),
        );
        let mut visible = NifBlock::new(5, "BSTriShape");
        visible.set_field(
            "Vertex Data",
            NifValue::Array(
                tetrahedron(visible_extent)
                    .map(|vertex| NifValue::Struct(IndexMap::from([("Vertex".to_string(), NifValue::Vec3(vertex))])))
                    .to_vec(),
            ),
        );
        nif.blocks.extend([shape, data, visible]);
        nif
    }

    fn compressed_mesh_bounds_game_units(nif: &NifFile) -> Aabb {
        let mesh = havok_native::collision::parse_fo4_compressed_mesh(&physics_blob(nif)).expect("compressed mesh");
        mesh.sections
            .iter()
            .flat_map(|section| section.vertices.iter())
            .map(|vertex| vertex.map(|value| f64::from(value * HAVOK_SCALE)))
            .fold(None, grow_aabb)
            .expect("collision vertices")
    }

    #[test]
    fn ni_tri_strips_collision_keeps_the_size_of_its_game_unit_data() {
        let mut nif = legacy_ni_tri_strips_nif(70.0);
        let mut report = ConvertFileReport::default();
        regenerate_fo4_collision(&mut nif, "fo3", &mut report);
        let [min, max] = compressed_mesh_bounds_game_units(&nif);
        for axis in 0..3 {
            let extent = max[axis] - min[axis];
            assert!((extent - 70.0).abs() < 0.5, "NiTriStripsData is game units, not Havok units: {extent}");
        }
        assert!(!report.legacy_collision_oversized, "{:?}", report.warnings);
    }

    fn fo3_mesh(relative: &str) -> std::path::PathBuf {
        std::env::var("MODKIT_FO3_MESH_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../extracted/fo3/meshes"))
            .join(relative)
    }

    #[test]
    #[ignore = "requires locally extracted Fallout 3 meshes"]
    fn local_constrained_gore_chunks_fall() {
        for (relative, bodies) in [
            ("gore/headbits01.nif", 6),
            ("gore/headbits01glowing.nif", 6),
            ("dlc05/gore/alienhead.nif", 6),
            ("gore/goreintestine01.nif", 5),
            ("gore/goretorsogore.nif", 9),
        ] {
            let (report, nif) = local_fo3_conversion(relative);
            for legacy in ["bhkCollisionObject", "bhkRigidBody", "bhkRagdollConstraint", "bhkLimitedHingeConstraint"] {
                assert!(nif.find_blocks(legacy).is_empty(), "{relative}: {legacy} left; {:#?}", report.warnings);
            }
            let summary = summary_bodies(&nif);
            assert_eq!(summary.len(), bodies, "{relative}");
            assert!(summary.iter().all(|body| body["motion_id"] != i32::MAX), "{relative}: a static chunk: {summary:#?}");
            // FO4 dismemberment reads every collision object's Body ID out of the first one's system, so one system per
            // chunk crashes.
            assert_eq!(nif.find_blocks("bhkPhysicsSystem").len(), 1, "{relative}: {:#?}", report.warnings);
            let mut ids = nif.find_blocks("bhkNPCollisionObject").into_iter().map(|id| match nif.blocks[id].get_field("Body ID") {
                Some(NifValue::UInt(body)) => *body,
                other => panic!("{relative}: Body ID {other:?}"),
            }).collect::<Vec<_>>();
            ids.sort_unstable();
            assert_eq!(ids, (0..bodies as u64).collect::<Vec<_>>(), "{relative}");
        }
    }

    fn local_fo3_conversion(relative: &str) -> (ConvertFileReport, NifFile) {
        let source = fo3_mesh(relative);
        let temp = tempfile::tempdir().unwrap();
        let out = temp.path().join("out.nif");
        let report = convert_nif_file(&source, &out, "fo3", "fo4", None, &ConvertFileOptions::default()).unwrap();
        (report, NifFile::load(out).unwrap())
    }

    /// The shape's node carries -34.28 X and the plain bhkRigidBody keeps a stale Translation; raw vertices would put the
    /// pickup hull half a meter off.
    #[test]
    fn legacy_dynamic_collision_follows_the_visible_mesh_node_transform() {
        let mut nif = NifFile::default();
        let mut root = NifBlock::new(0, "NiNode");
        root.set_field("Children", NifValue::Array(vec![NifValue::Ref(1)]));
        let mut shape = NifBlock::new(1, "BSTriShape");
        shape.set_field("Translation", NifValue::Vec3([-34.28, 0.0, -0.28]));
        let corners = [[27.6, -8.7, -0.3], [41.0, 8.7, 0.3]];
        shape.set_field(
            "Vertex Data",
            NifValue::Array(
                corners
                    .iter()
                    .map(|v| NifValue::Struct(IndexMap::from([("Vertex".to_string(), NifValue::Vec3(*v))])))
                    .collect(),
            ),
        );
        nif.blocks.extend([root, shape]);

        let vertices = collect_geometry_vertices(&nif, 0);
        let center_x = (vertices[0][0] + vertices[1][0]) / 2.0;
        assert!(center_x.abs() < 0.1, "{vertices:?}");

        let mut bsx = NifBlock::new(2, "BSXFlags");
        bsx.set_field("Integer Data", NifValue::UInt(0x42));
        let mut collision = NifBlock::new(3, "bhkCollisionObject");
        collision.set_field("Body", NifValue::Ref(4));
        let mut body = NifBlock::new(4, "bhkRigidBody");
        body.set_field(
            "Rigid Body Info:550_660",
            NifValue::Struct(IndexMap::from([
                (
                    "Havok Filter".to_string(),
                    NifValue::Struct(IndexMap::from([("Layer:FO".to_string(), NifValue::UInt(10))])),
                ),
                ("Motion System".to_string(), NifValue::UInt(4)),
                ("Mass".to_string(), NifValue::Float(1.0)),
                ("Translation".to_string(), NifValue::Vec4([4.76, -1.44, 0.04, 0.0])),
                ("Rotation".to_string(), NifValue::Vec4([0.0, 0.0, 0.7071, 0.7071])),
            ])),
        );
        nif.blocks.extend([bsx, collision, body]);
        let spec = legacy_dynamic_collision(&nif, &nif.blocks[3], "fnv", nif_collision_intent(&nif))
            .expect("legacy dynamic collision");
        assert_eq!(spec.position, [0.0; 4]);
        assert_eq!(spec.orientation, [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn legacy_collision_primitives_use_fo4_np_blocks() {
        let mut nif = NifFile::new("fo4");
        let parent_id = nif.add_block("NiNode", None);
        let vertices = [
            [-69.99125, -139.9825, -209.97375],
            [69.99125, 139.9825, 209.97375],
        ];

        build_box_collision(&mut nif, parent_id, &vertices, false, 1).expect("build collision");

        assert!(
            nif.blocks
                .iter()
                .any(|block| block.type_name == "bhkNPCollisionObject")
        );
        assert!(
            nif.blocks
                .iter()
                .any(|block| block.type_name == "bhkPhysicsSystem")
        );
        assert!(nif.blocks.iter().all(|block| !matches!(
            block.type_name.as_str(),
            "bhkCollisionObject" | "bhkRigidBody" | "bhkRigidBodyT" | "bhkBoxShape"
        )));
        let collision = nif
            .blocks
            .iter()
            .find(|block| block.type_name == "bhkNPCollisionObject")
            .expect("collision object");
        let blob = collision_physics_blob(&nif, collision).expect("collision blob");
        let summary = havok_native::api::havok_collision_summary(&blob).expect("collision summary");
        assert!(!summary.contains("\"n_vertices\":0"));

        let mut nif = NifFile::default();
        let mut bsx = NifBlock::new(0, "BSXFlags");
        bsx.set_field("Integer Data", NifValue::UInt(0x42));
        let mut collision = NifBlock::new(1, "bhkCollisionObject");
        collision.set_field("Body", NifValue::Ref(2));
        let mut body = NifBlock::new(2, "bhkRigidBodyT");
        body.set_field("Shape", NifValue::Ref(3));
        body.set_field(
            "Rigid Body Info:550_660",
            NifValue::Struct(IndexMap::from([
                (
                    "Havok Filter".to_string(),
                    NifValue::Struct(IndexMap::from([(
                        "Layer:FO".to_string(),
                        NifValue::UInt(FO4_CLUTTER_LAYER.into()),
                    )])),
                ),
                ("Motion System".to_string(), NifValue::UInt(2)),
                ("Mass".to_string(), NifValue::Float(2.5)),
                ("Friction".to_string(), NifValue::Float(0.75)),
                ("Restitution".to_string(), NifValue::Float(0.9)),
                (
                    "Translation".to_string(),
                    NifValue::Vec4([1.0, 2.0, 3.0, 0.0]),
                ),
                ("Rotation".to_string(), NifValue::Vec4([0.0, 0.0, 0.0, 1.0])),
            ])),
        );
        let mut sphere = NifBlock::new(3, "bhkSphereShape");
        sphere.set_field("Radius", NifValue::Float(7.0));
        nif.blocks.extend([bsx, collision, body, sphere]);

        let spec =
            legacy_dynamic_collision(&nif, &nif.blocks[1], "fnv", nif_collision_intent(&nif))
                .expect("legacy dynamic collision");

        assert_eq!(spec.mass, 2.5);
        assert_eq!(spec.friction, 0.75);
        assert_eq!(spec.restitution, 0.9);
        assert!((spec.position[0] - LEGACY_HAVOK_UNIT_SCALE).abs() < 0.0001);
        assert!(matches!(
            spec.shape,
            Some(MultiBodyShape::Sphere { radius, position: [0.0, 0.0, 0.0] })
                if (radius - 7.0 * LEGACY_HAVOK_UNIT_SCALE).abs() < 0.0001
        ));

        let mut built = NifFile::default();
        built.blocks.push(NifBlock::new(0, "NiNode"));
        build_dynamic_legacy_collision(&mut built, 0, &[], spec).expect("dynamic sphere collision");
        let blob = collision_physics_blob(
            &built,
            built.blocks.iter().find(|block| block.type_name == "bhkNPCollisionObject").expect("collision object"),
        )
        .expect("collision blob");
        let summary = havok_native::api::havok_collision_summary(&blob).expect("collision summary");
        assert!(summary.contains("hknpSphereShape"), "{summary}");
        assert!(!summary.contains("hknpConvexPolytopeShape"), "{summary}");

        // A PROPS body moves like clutter, unless a constraint ties its assembly.
        let mut info = struct_fields(nif.blocks[2].get_field("Rigid Body Info:550_660")).unwrap().clone();
        info.insert(
            "Havok Filter".to_string(),
            NifValue::Struct(IndexMap::from([("Layer:FO".to_string(), NifValue::UInt(10))])),
        );
        nif.blocks[2].set_field("Rigid Body Info:550_660", NifValue::Struct(info));
        let moves = |nif: &NifFile| {
            legacy_dynamic_collision(nif, &nif.blocks[1], "fnv", nif_collision_intent(nif)).is_some()
        };
        assert!(moves(&nif), "a PROPS body with mass moves");
        nif.blocks.push(NifBlock::new(4, "bhkLimitedHingeConstraint"));
        assert!(!moves(&nif), "a hinged assembly stays where it hangs");

        let mut nif = NifFile::default();

        let root = NifBlock::new(0, "NiNode");
        let mut collision = NifBlock::new(1, "bhkCollisionObject");
        collision.set_field("Body", NifValue::Ref(2));
        let mut body = NifBlock::new(2, "bhkRigidBody");
        body.set_field("Shape", NifValue::Ref(3));
        let mut mopp = NifBlock::new(3, "bhkMoppBvTreeShape");
        mopp.set_field("Shape", NifValue::Ref(4));
        let mut strips = NifBlock::new(4, "bhkNiTriStripsShape");
        strips.set_field("Strips Data", NifValue::Array(vec![NifValue::Ref(5)]));
        let data = NifBlock::new(5, "NiTriStripsData");
        nif.blocks
            .extend([root, collision, body, mopp, strips, data]);

        let mut subtree = HashSet::new();
        collect_collision_subtree(&nif, 1, &mut subtree);

        assert_eq!(subtree, HashSet::from([1, 2, 3, 4, 5]));

        let mut nif = fnv_packed_strips_nif("bhkRigidBody", [0.0, 0.0, 0.0, 0.0]);
        nif.blocks[4].set_field("Data", NifValue::Ref(-1));
        let mut geometry = NifBlock::new(6, "BSTriShape");
        geometry.set_field("Name", NifValue::String("Rock01:0".to_string()));
        geometry.set_field(
            "Vertex Data",
            NifValue::Array(vec![
                NifValue::Vec3([0.0, 0.0, 0.0]),
                NifValue::Vec3([70.0, 0.0, 0.0]),
                NifValue::Vec3([0.0, 70.0, 0.0]),
                NifValue::Vec3([0.0, 0.0, 70.0]),
            ]),
        );
        nif.blocks.push(geometry);
        nif.blocks[0].set_field("Children", NifValue::Array(vec![NifValue::Ref(6)]));

        let mut report = ConvertFileReport::default();
        regenerate_fo4_collision(&mut nif, "fnv", &mut report);

        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("source shape unsupported")),
            "a failed source decode must be reported, got {:?}",
            report.warnings
        );
    }

    /// A MOPP-wrapped packed tri-strips mesh under a `bhkRigidBodyT`, whose translation is baked into the shape. Geometry is a
    /// unit tetrahedron offset by the body translation.
    fn fnv_packed_strips_nif(body_type: &str, translation: [f32; 4]) -> NifFile {
        let mut nif = NifFile::new("fnv");
        let mut root = NifBlock::new(0, "NiNode");
        root.set_field("Name", NifValue::String("Rock01".to_string()));
        root.set_field("Collision Object", NifValue::Ref(1));

        let mut collision = NifBlock::new(1, "bhkCollisionObject");
        collision.set_field("Target", NifValue::Ref(0));
        collision.set_field("Body", NifValue::Ref(2));

        let mut body = NifBlock::new(2, body_type);
        body.set_field("Shape", NifValue::Ref(3));
        body.set_field(
            "Rigid Body Info:550_660",
            NifValue::Struct(IndexMap::from([
                (
                    "Havok Filter".to_string(),
                    NifValue::Struct(IndexMap::from([(
                        "Layer:FO".to_string(),
                        NifValue::UInt(1),
                    )])),
                ),
                ("Motion System".to_string(), NifValue::UInt(7)),
                ("Mass".to_string(), NifValue::Float(0.0)),
                ("Translation".to_string(), NifValue::Vec4(translation)),
                ("Rotation".to_string(), NifValue::Vec4([0.0, 0.0, 0.0, 1.0])),
            ])),
        );

        let mut mopp = NifBlock::new(3, "bhkMoppBvTreeShape");
        mopp.set_field("Shape", NifValue::Ref(4));

        let mut shape = NifBlock::new(4, "bhkPackedNiTriStripsShape");
        shape.set_field("Data", NifValue::Ref(5));
        shape.set_field("Scale", NifValue::Vec4([1.0, 1.0, 1.0, 0.0]));

        let mut data = NifBlock::new(5, "hkPackedNiTriStripsData");
        data.set_field("Compressed", NifValue::UInt(0));
        data.set_field(
            "Vertices",
            NifValue::Array(vec![
                NifValue::Vec3([0.0, 0.0, 0.0]),
                NifValue::Vec3([10.0, 0.0, 0.0]),
                NifValue::Vec3([0.0, 10.0, 0.0]),
                NifValue::Vec3([0.0, 0.0, 10.0]),
            ]),
        );
        let triangle = |v1: u64, v2: u64, v3: u64| {
            NifValue::Struct(IndexMap::from([(
                "Triangle".to_string(),
                NifValue::Struct(IndexMap::from([
                    ("v1".to_string(), NifValue::UInt(v1)),
                    ("v2".to_string(), NifValue::UInt(v2)),
                    ("v3".to_string(), NifValue::UInt(v3)),
                ])),
            )]))
        };
        data.set_field(
            "Triangles",
            NifValue::Array(vec![
                triangle(0, 1, 2),
                triangle(0, 1, 3),
                triangle(0, 2, 3),
                triangle(1, 2, 3),
            ]),
        );

        nif.blocks.clear();
        nif.blocks
            .extend([root, collision, body, mopp, shape, data]);
        nif
    }

    #[test]
    fn same_named_nodes_each_keep_their_own_collision() {
        let mut nif = fnv_packed_strips_nif("bhkRigidBody", [0.0; 4]);
        for mut block in nif.blocks.clone() {
            block.block_id += 6;
            for field in ["Collision Object", "Target", "Body", "Shape", "Data"] {
                if let Some(NifValue::Ref(id)) = block.get_field(field).cloned() {
                    block.set_field(field, NifValue::Ref(id + 6));
                }
            }
            nif.blocks.push(block);
        }
        let mut root = NifBlock::new(12, "NiNode");
        root.set_field("Children", NifValue::Array(vec![NifValue::Ref(0), NifValue::Ref(6)]));
        nif.blocks.push(root);
        nif.header.footer_roots = vec![12];

        regenerate_fo4_collision(&mut nif, "fo3", &mut ConvertFileReport::default());

        let walls: Vec<&NifBlock> =
            nif.blocks.iter().filter(|block| string_field(block, "Name").as_deref() == Some("Rock01")).collect();
        assert_eq!(walls.len(), 2);
        for wall in walls {
            let collision = field_ref(wall, "Collision Object").filter(|id| *id >= 0).expect("collision");
            assert_eq!(nif.blocks[collision as usize].type_name, "bhkNPCollisionObject");
        }
    }

    fn physics_blob(nif: &NifFile) -> Vec<u8> {
        let physics = nif
            .blocks
            .iter()
            .find(|block| block.type_name == "bhkPhysicsSystem")
            .expect("physics system");
        crate::cloth::byte_array_to_bytes(physics.get_field("Binary Data").expect("binary data"))
            .expect("blob")
    }

    #[test]
    fn movable_compound_requires_authored_motion_and_complete_convex_children() {
        use havok_native::collision::{CompoundChild, SourceMassDistribution, build_fo4_compound_collision};
        let mut hull = CompoundChild {
            transform: CompoundChild::identity_transform(),
            kind: CompoundChildKind::Polytope {
                vertices: vec![[0., 0., 0.], [1., 0., 0.], [0., 1., 0.], [0., 0., 1.]],
            },
        };
        let first = hull.clone();
        hull.transform[0][3] = 2.;
        let opts = BuildOptions { mass: 2., ..Default::default() };
        let bytes = build_fo4_compound_collision(&[first, hull], &opts).unwrap();
        let mut body = SourceCollisionContext::new(&bytes).extract_body(0).unwrap();
        let meta = SourceBodyMetadata {
            body_flags: Some(128), motion_type: Some(2), layer: Some(4), body_mass: Some(30.),
            orientation: Some([0., 0., 0., 1.]), position: Some([0.; 4]), ..Default::default()
        };
        let dist = SourceMassDistribution { volume: 2., unit_inertia: [1.; 3],
            center_of_mass: [0.; 3], major_axis_space: [0., 0., 0., 1.] };
        assert!(source_is_movable_convex_compound(&body, meta, Some(dist)));
        for bad in [
            SourceBodyMetadata { motion_type: Some(1), ..meta },
            SourceBodyMetadata { body_mass: Some(0.), ..meta },
            SourceBodyMetadata { material_trigger_type: Some(2), ..meta },
        ] {
            assert!(!source_is_movable_convex_compound(&body, bad, Some(dist)));
        }
        assert!(!source_is_movable_convex_compound(&body, meta, None));
        let invalid = SourceMassDistribution { unit_inertia: [f32::NAN; 3], ..dist };
        assert!(!source_is_movable_convex_compound(&body, meta, Some(invalid)));
        body.source_compound_children.pop();
        assert!(!source_is_movable_convex_compound(&body, meta, Some(dist)));
    }

    #[test]
    #[ignore = "requires locally extracted FO76 base meshes"]
    fn local_movable_world_model_builds_motion_from_source_compounds() {
        let meshes = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extracted/fo76/meshes");
        let temp = tempfile::tempdir().unwrap();
        let named = temp.path().join("anonymous-model.nif");
        let output = temp.path().join("output.nif");
        for (path, movable) in [
            ("setdressing/shoppingcart/shoppingcart.nif", Some(true)),
            ("props/bucketsandbaskets/shoppingbasket.nif", Some(true)),
            ("props/surgicaltools/surgicaltray.nif", Some(true)),
            ("props/garage/wrenchgarage01.nif", Some(true)),
            ("props/garage/wrenchgarage02.nif", Some(true)),
            ("props/teapot01.nif", Some(true)),
            ("props/bucketsandbaskets/shoppingbasket.nif", Some(false)),
            ("setdressing/whitespring/whitespringlamp03off.nif", Some(false)),
            ("props/bucketsandbaskets/shoppingbasket.nif", None),
        ] {
            source_vfs::copy(meshes.join(path), &named).unwrap();
            let source = physics_blob(&NifFile::load(&named).unwrap());
            let metadata = SourceCollisionContext::new(&source).body_metadata(0);
            let options = ConvertFileOptions { movable_world_model: movable, ..Default::default() };
            let report = convert_nif_file(&named, &output, "fo76", "fo4", None, &options).unwrap();
            assert_eq!(report.warnings.iter().any(|w| w.contains("record ownership is unavailable")), movable.is_none());
            let blob = physics_blob(&NifFile::load(&output).unwrap());
            let summary: serde_json::Value = serde_json::from_str(
                &havok_native::api::havok_collision_summary(&blob).unwrap(),
            ).unwrap();
            let body = &summary["bodies"][0];
            assert_eq!(body["shape_class"], "hknpDynamicCompoundShape", "{path}");
            if movable == Some(true) {
                assert_eq!(body["layer"], 4, "{path}");
                assert_eq!(body["motion_id"], 0, "{path}");
                let inverse_mass = body["inverse_mass"].as_f64().unwrap() as f32;
                assert!((inverse_mass * metadata.body_mass.unwrap() - 1.0).abs() < 1e-6, "{path}");
                let result = SourceCollisionContext::new(&blob).body_metadata(0);
                assert_eq!(result.position, metadata.position, "{path}");
                assert_eq!(result.orientation, metadata.orientation, "{path}");
            } else {
                assert_eq!(body["layer"], 1, "{path}");
                assert_eq!(body["motion_id"], i32::MAX, "{path}");
            }
            let previews = |bytes: &[u8]| {
                havok_native::collision::extract_preview_meshes_from_blob(bytes, 1.0, Some(0)).unwrap()
            };
            let old = previews(&source);
            let new = previews(&blob);
            assert_eq!(new.len(), old.len(), "{path}");
            for (before, after) in old.iter().zip(new) {
                assert_eq!(after.triangles, before.triangles, "{path}");
                assert_eq!(after.vertices.len(), before.vertices.len(), "{path}");
                for (a, b) in after.vertices.iter().flatten().zip(before.vertices.iter().flatten()) {
                    assert!((a - b).abs() < 1e-5, "{path}");
                }
            }
        }
    }

    #[test]
    fn fnv_packed_tri_strips_collision_becomes_wound_fo4_mesh() {
        let mut nif = fnv_packed_strips_nif("bhkRigidBody", [0.0, 0.0, 0.0, 0.0]);
        let mut report = ConvertFileReport::default();
        regenerate_fo4_collision(&mut nif, "fnv", &mut report);

        let summary =
            havok_native::api::havok_collision_summary(&physics_blob(&nif)).expect("summary");
        assert!(
            summary.contains("hknpCompressedMeshShape"),
            "packed tri strips must convert to an FO4 mesh, got {summary}"
        );
        assert!(
            !summary.contains("hknpConvexPolytopeShape"),
            "packed tri strips must not collapse to an AABB box, got {summary}"
        );

        let mut nif = fnv_packed_strips_nif("bhkRigidBody", [0.0, 0.0, 0.0, 0.0]);
        let mut report = ConvertFileReport::default();
        regenerate_fo4_collision(&mut nif, "fnv", &mut report);

        // The source tetrahedron spans 10 legacy Havok units per axis, which is 1.0 FO4 Havok unit, roughly 70 game units.
        let preview = havok_native::api::havok_collision_preview(&physics_blob(&nif), 1.0, Some(0))
            .expect("preview");
        let mut max = f32::MIN;
        for axis in ["\"x\":", "\"y\":", "\"z\":"] {
            for chunk in preview.split(axis).skip(1) {
                let value = chunk
                    .trim_start()
                    .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e'))
                    .next()
                    .unwrap_or_default();
                if let Ok(value) = value.parse::<f32>() {
                    max = max.max(value);
                }
            }
        }
        assert!(
            (max - 1.0).abs() < 0.05,
            "expected a 1.0 FO4-Havok-unit extent from 10 legacy units, got {max}"
        );

        let mut plain = fnv_packed_strips_nif("bhkRigidBody", [0.0, 0.0, 20.0, 0.0]);
        let mut transformed = fnv_packed_strips_nif("bhkRigidBodyT", [0.0, 0.0, 20.0, 0.0]);
        let mut report = ConvertFileReport::default();
        regenerate_fo4_collision(&mut plain, "fnv", &mut report);
        regenerate_fo4_collision(&mut transformed, "fnv", &mut report);

        assert_ne!(
            physics_blob(&plain),
            physics_blob(&transformed),
            "bhkRigidBodyT must bake its translation into the shape; bhkRigidBody must not"
        );

        let mut nif = fnv_packed_strips_nif("bhkRigidBody", [0.0, 0.0, 0.0, 0.0]);
        let mut report = ConvertFileReport::default();
        regenerate_fo4_collision(&mut nif, "fnv", &mut report);

        let decoded = havok_native::collision::parse_fo4_compressed_mesh(&physics_blob(&nif))
            .expect("compressed mesh");
        let total: usize = decoded
            .sections
            .iter()
            .map(|section| section.triangles.len())
            .sum();
        // Orientation must not duplicate geometry: duplicated opposing faces make
        // the player sink and bounce on anything walkable.
        assert_eq!(total, 4, "source triangles must not be duplicated");

        // The fixture's source winding is deliberately inconsistent, as FNV's is.
        let (consistent, shared) = edge_orientation(&decoded);
        assert_eq!(
            consistent, shared,
            "every shared edge must be consistently oriented after conversion"
        );
    }

    fn edge_orientation(
        mesh: &havok_native::collision::compressed_mesh::CompressedMeshData,
    ) -> (usize, usize) {
        use std::collections::HashMap;
        let mut welded: HashMap<[i64; 3], u32> = HashMap::new();
        let mut directed: HashMap<(u32, u32), usize> = HashMap::new();
        for section in &mesh.sections {
            let mut canonical = Vec::with_capacity(section.vertices.len());
            for vertex in &section.vertices {
                let key = vertex.map(|value| (value * 2000.0).round() as i64);
                let next = welded.len() as u32;
                canonical.push(*welded.entry(key).or_insert(next));
            }
            for triangle in &section.triangles {
                let [a, b, c] = [
                    canonical[triangle[0] as usize],
                    canonical[triangle[1] as usize],
                    canonical[triangle[2] as usize],
                ];
                if a == b || b == c || a == c {
                    continue;
                }
                for edge in [(a, b), (b, c), (c, a)] {
                    *directed.entry(edge).or_default() += 1;
                }
            }
        }
        let mut shared = 0usize;
        let mut consistent = 0usize;
        for (&(u, v), &count) in &directed {
            if u > v {
                continue;
            }
            let reverse = directed.get(&(v, u)).copied().unwrap_or(0);
            if count > 0 && reverse > 0 {
                shared += 1;
                consistent += 1;
            } else if count > 1 {
                shared += 1;
            }
        }
        (consistent, shared)
    }

    #[test]
    fn scene_object_flags_and_markers_use_fo4_layout() {
        let mut nif = NifFile::default();
        let mut root = NifBlock::new(0, "NiNode");
        root.set_field("Name", NifValue::String("ToxicStone01".to_string()));
        root.set_field("Flags", NifValue::UInt(0x2000_500E));
        root.set_field("Children", NifValue::Array(vec![NifValue::Ref(1)]));

        let mut child = NifBlock::new(1, "NiNode");
        child.set_field("Name", NifValue::String("L1_ToxicStone01".to_string()));
        child.set_field("Flags", NifValue::UInt(0x2000_000E));

        let mut marker = NifBlock::new(2, "NiNode");
        marker.set_field("Name", NifValue::String("EditorMarker".to_string()));
        marker.set_field("Flags", NifValue::UInt(0x2000_000E));

        let mut bridge = NifBlock::new(3, "NiNode");
        bridge.set_field("Name", NifValue::String("TempBridge01".to_string()));
        bridge.set_field("Flags", NifValue::UInt(0x2008_000E));

        nif.blocks.extend([root, child, marker, bridge]);
        let mut report = ConvertFileReport::default();

        normalize_fo76_fo4_scene_node_flags(&mut nif, &mut report);

        assert_eq!(value_u64(nif.blocks[0].get_field("Flags")), Some(0x500E));
        assert_eq!(value_u64(nif.blocks[1].get_field("Flags")), Some(0x000E));
        assert_eq!(
            value_u64(nif.blocks[2].get_field("Flags")),
            Some(0x2000_000E)
        );
        assert_eq!(
            value_u64(nif.blocks[3].get_field("Flags")),
            Some(0x2008_000E)
        );
        assert!(
            report
                .changes
                .iter()
                .any(|change| change.contains("Normalized FO76 scene node flags for FO4"))
        );

        let mut nif = NifFile::default();
        for type_name in [
            "NiNode",
            "NiBillboardNode",
            "NiParticleSystem",
            "BSTriShape",
        ] {
            let mut block = NifBlock::new(nif.blocks.len(), type_name);
            block.set_field("Flags", NifValue::UInt(0x8000E));
            nif.blocks.push(block);
        }
        let mut alpha = NifBlock::new(nif.blocks.len(), "NiAlphaProperty");
        alpha.set_field("Flags", NifValue::UInt(237));
        nif.blocks.push(alpha);
        let mut report = ConvertFileReport::default();

        normalize_legacy_fo4_av_flags(&mut nif, &mut report);

        for block in &nif.blocks[..4] {
            assert_eq!(value_u64(block.get_field("Flags")), Some(0xE));
        }
        assert_eq!(value_u64(nif.blocks[4].get_field("Flags")), Some(237));
        assert!(
            report
                .changes
                .iter()
                .any(|change| change.contains("pre-FO4 0x80000 flag"))
        );

        let mut nif = NifFile::default();
        let mut marker = NifBlock::new(0, "BSFurnitureMarker");
        marker.set_field("Name", NifValue::String("FRN".to_string()));
        marker.set_field("Num Positions", NifValue::UInt(3));
        let entry = |offset: [f32; 3], orientation: u64, kind: u64| {
            NifValue::Struct(IndexMap::from([
                ("Offset".to_string(), NifValue::Vec3(offset)),
                ("Orientation".to_string(), NifValue::UInt(orientation)),
                ("Position Ref 1".to_string(), NifValue::UInt(kind)),
                ("Position Ref 2".to_string(), NifValue::UInt(kind)),
            ]))
        };
        marker.set_field(
            "Positions",
            NifValue::Array(vec![
                entry([-51.62, 0.0, 3.0], 1571, 11),
                entry([51.31, 0.0, 3.0], 4712, 12),
                entry([0.0, 55.01, 3.0], 3142, 14),
            ]),
        );
        nif.blocks.push(marker);
        let mut report = ConvertFileReport::default();

        normalize_legacy_furniture_markers(&mut nif, &mut report);

        let marker = &nif.blocks[0];
        assert_eq!(marker.type_name, "BSFurnitureMarkerNode");
        let NifValue::Array(positions) = marker.get_field("Positions").unwrap() else {
            panic!("expected furniture positions");
        };
        assert_eq!(positions.len(), 1, "one seat");
        assert_eq!(value_u64(marker.get_field("Num Positions")), Some(1));
        let NifValue::Struct(position) = &positions[0] else {
            panic!("expected furniture position");
        };
        let [x, y, z] = vec3_value(position.get("Offset")).unwrap();
        assert!(x.abs() < 0.2 && y.abs() < 0.2 && z == 3.0, "{x} {y} {z}");
        assert!(value_f64(position.get("Heading")).unwrap().abs() < 0.01);
        assert_eq!(value_u64(position.get("Animation Type")), Some(1), "Sit");
        assert_eq!(value_u64(position.get("Entry Properties")), Some(13), "front, right and left");
        assert!(!position.contains_key("Position Ref 1"));
        assert!(
            report
                .changes
                .iter()
                .any(|change| change.contains("Legacy furniture markers"))
        );
    }

    #[test]
    fn fo76_unskinned_segments_reset_to_the_unsegmented_layout() {
        let fo76_segment = |start: u64, primitives: u64, subs: Vec<NifValue>| {
            NifValue::Struct(IndexMap::from([
                ("Start Index".to_string(), NifValue::UInt(start)),
                ("Num Primitives".to_string(), NifValue::UInt(primitives)),
                ("Parent Array Index".to_string(), NifValue::UInt(0xFFFF_FFFF)),
                ("Num Sub Segments".to_string(), NifValue::UInt(subs.len() as u64)),
                ("Sub Segment".to_string(), NifValue::Array(subs)),
            ]))
        };
        let fo76_shape = |block_id: usize, skin: i32| {
            let mut shape = NifBlock::new(block_id, "BSSubIndexTriShape");
            shape.set_field("Skin", NifValue::Ref(skin));
            shape.set_field("Num Primitives", NifValue::UInt(3801));
            shape.set_field("Num Segments", NifValue::UInt(4));
            shape.set_field("Total Segments", NifValue::UInt(5));
            shape.set_field(
                "Segment",
                NifValue::Array(vec![
                    fo76_segment(0, 76, Vec::new()),
                    fo76_segment(0, 0, Vec::new()),
                    fo76_segment(0, 0, Vec::new()),
                    fo76_segment(228, 3725, vec![NifValue::UInt(228)]),
                ]),
            );
            shape.set_field(
                "Segment Data",
                NifValue::Struct(IndexMap::from([(
                    "Per Segment Data".to_string(),
                    NifValue::Array(vec![segment_user_index_entry(59)]),
                )])),
            );
            shape
        };
        let mut nif = NifFile::default();
        nif.blocks = vec![NifBlock::new(0, "NiNode"), fo76_shape(1, -1), NifBlock::new(2, "BSSkin::Instance"), fo76_shape(3, 2)];
        let mut report = ConvertFileReport::default();

        unsegment_fo76_static_sub_index_shapes(&mut nif, &mut report);

        let unskinned = &nif.blocks[1];
        assert_eq!(value_u64(unskinned.get_field("Total Segments")), Some(4));
        assert!(unskinned.get_field("Segment Data").is_none());
        let Some(NifValue::Array(segments)) = unskinned.get_field("Segment") else {
            panic!("segments");
        };
        let counts: Vec<_> = segments
            .iter()
            .map(|segment| match segment {
                NifValue::Struct(fields) => (
                    value_u64(fields.get("Start Index")),
                    value_u64(fields.get("Num Primitives")),
                    value_u64(fields.get("Num Sub Segments")),
                ),
                _ => panic!("segment"),
            })
            .collect();
        assert_eq!(counts, vec![(Some(0), Some(0), Some(0)), (Some(0), Some(0), Some(0)), (Some(0), Some(0), Some(0)), (Some(0), Some(3801), Some(0))]);
        assert_eq!(segment_user_indices(&nif.blocks[3]), vec![59], "skinned shapes keep FO76's segments");
        assert!(report.changes.iter().any(|change| change.contains("1 shape(s) reset")));

        let mut again = ConvertFileReport::default();
        unsegment_fo76_static_sub_index_shapes(&mut nif, &mut again);
        assert!(again.changes.is_empty(), "already unsegmented shapes are left alone");
    }

    #[test]
    fn fo76_segment_32_and_cloth_bone_remaps() {
        assert!(is_fo76_cloth_bone_name("Hair_C_Cloth00"));
        assert!(is_fo76_cloth_bone_name("Hair_L_Cloth01"));
        assert!(is_fo76_cloth_bone_name("Hair_R_Cloth02"));
        assert!(is_fo76_cloth_bone_name("Cloth_BoneA00"));
        assert!(is_fo76_cloth_bone_name("Cloth00\0"));
        assert!(is_fo76_cloth_bone_name("Cloth_A00"));
        assert!(!is_fo76_cloth_bone_name("Clothing"));
        assert!(!is_fo76_cloth_bone_name("Hair_Cloth_Root"));
        assert!(!is_fo76_cloth_bone_name("DefaultClothPose"));
        assert!(!is_fo76_cloth_bone_name("HEAD"));

        let mut nif = segmented_skin_nif(&["HEAD", "Head_skin"], false);
        let mut report = ConvertFileReport::default();

        normalize_fo76_headwear_segments(&mut nif, &mut report);

        let shape = segmented_test_shape(&nif);
        assert_eq!(segment_user_indices(shape), vec![0, 1, 30]);
        assert!(
            report
                .changes
                .iter()
                .any(|change| change.contains("FO76 headwear segments"))
        );

        let mut nif = segmented_skin_nif(
            &["Chest_skin", "Chest_Rear_Skin", "HEAD", "Head_skin"],
            false,
        );
        let mut report = ConvertFileReport::default();

        normalize_fo76_headwear_segments(&mut nif, &mut report);

        let shape = segmented_test_shape(&nif);
        assert_eq!(segment_user_indices(shape), vec![0, 1, 30]);

        let mut nif = segmented_skin_nif(
            &[
                "Chest",
                "Chest_Rear_Skin",
                "Chest_skin",
                "LArm_Collarbone",
                "LArm_Collarbone_skin",
                "LBreast_skin",
                "Neck_Low_skin",
                "Neck_skin",
                "RArm_Collarbone",
                "RArm_Collarbone_skin",
                "RBreast_skin",
                "HEAD",
                "Head_skin",
                "Neck",
                "Neck1_skin",
            ],
            false,
        );
        let mut report = ConvertFileReport::default();

        normalize_fo76_headwear_segments(&mut nif, &mut report);

        let shape = segmented_test_shape(&nif);
        assert_eq!(segment_user_indices(shape), vec![0, 1, 30]);

        let mut nif = segmented_skin_nif(&["Pelvis"], false);
        let mut report = ConvertFileReport::default();

        normalize_fo76_headwear_segments(&mut nif, &mut report);

        let shape = segmented_test_shape(&nif);
        assert_eq!(segment_user_indices(shape), vec![0, 1, 32]);
        assert!(report.changes.is_empty());

        let mut nif = segmented_skin_nif(&["HEAD", "Head_skin"], true);
        let mut report = ConvertFileReport::default();

        normalize_fo76_headwear_segments(&mut nif, &mut report);

        let shape = segmented_test_shape(&nif);
        assert_eq!(segment_user_indices(shape), vec![0, 1, 32]);
        assert!(report.changes.is_empty());

        {
            let mut nif = NifFile::default();
            let mut root = NifBlock::new(0, "NiNode");
            root.set_field("Name", NifValue::String("Root".to_string()));
            root.set_field("Num Children", NifValue::UInt(2));
            root.set_field(
                "Children",
                NifValue::Array(vec![NifValue::Ref(1), NifValue::Ref(2)]),
            );
            let mut supported_bone = NifBlock::new(1, "NiNode");
            supported_bone.set_field("Name", NifValue::String("Pelvis".to_string()));
            let mut cloth_bone = NifBlock::new(2, "NiNode");
            cloth_bone.set_field("Name", NifValue::String("Cloth_BoneA00".to_string()));

            let mut skin_data = NifBlock::new(3, "BSSkin::BoneData");
            skin_data.set_field("Num Bones", NifValue::UInt(2));
            skin_data.set_field(
                "Bone List",
                NifValue::Array(vec![
                    NifValue::Struct(IndexMap::from([(
                        "Translation".to_string(),
                        NifValue::Vec3([0.0, 0.0, 0.0]),
                    )])),
                    NifValue::Struct(IndexMap::from([(
                        "Translation".to_string(),
                        NifValue::Vec3([1.0, 0.0, 0.0]),
                    )])),
                ]),
            );

            let mut skin = NifBlock::new(4, "BSSkin::Instance");
            skin.set_field("Data", NifValue::Ref(3));
            skin.set_field("Num Bones", NifValue::UInt(2));
            skin.set_field(
                "Bones",
                NifValue::Array(vec![NifValue::Ref(1), NifValue::Ref(2)]),
            );

            let mut shape = NifBlock::new(5, "BSSubIndexTriShape");
            shape.set_field("Skin", NifValue::Ref(4));
            shape.set_field(
                "Vertex Data",
                NifValue::Array(vec![NifValue::Struct(IndexMap::from([
                    (
                        "Bone Indices".to_string(),
                        NifValue::Array(vec![
                            NifValue::UInt(0),
                            NifValue::UInt(1),
                            NifValue::UInt(0),
                            NifValue::UInt(0),
                        ]),
                    ),
                    (
                        "Bone Weights".to_string(),
                        NifValue::Array(vec![
                            NifValue::Float(0.25),
                            NifValue::Float(0.75),
                            NifValue::Float(0.0),
                            NifValue::Float(0.0),
                        ]),
                    ),
                ]))]),
            );

            nif.blocks
                .extend([root, supported_bone, cloth_bone, skin_data, skin, shape]);

            let mut report = ConvertFileReport::default();
            fold_fo76_cloth_skin_bones(&mut nif, &mut report);

            assert!(
                nif.blocks
                    .iter()
                    .all(|block| !is_fo76_cloth_bone_block(block))
            );
            let root = nif
                .blocks
                .iter()
                .find(|block| string_field(block, "Name").as_deref() == Some("Root"))
                .unwrap();
            let children = ref_array(root.get_field("Children"));
            assert_eq!(value_u64(root.get_field("Num Children")), Some(1));
            assert_eq!(children.len(), 1);
            assert_eq!(
                string_field(nif.get_block(children[0] as usize).unwrap(), "Name").as_deref(),
                Some("Pelvis")
            );

            let skin = nif
                .blocks
                .iter()
                .find(|block| block.type_name == "BSSkin::Instance")
                .unwrap();
            let bones = ref_array(skin.get_field("Bones"));
            assert_eq!(value_u64(skin.get_field("Num Bones")), Some(1));
            assert_eq!(bones.len(), 1);
            assert_eq!(
                string_field(nif.get_block(bones[0] as usize).unwrap(), "Name").as_deref(),
                Some("Pelvis")
            );

            let data_id = field_ref(skin, "Data").unwrap() as usize;
            let skin_data = nif.get_block(data_id).unwrap();
            assert_eq!(value_u64(skin_data.get_field("Num Bones")), Some(1));
            assert_eq!(value_array(skin_data.get_field("Bone List")).len(), 1);

            let shape = nif
                .blocks
                .iter()
                .find(|block| block.type_name == "BSSubIndexTriShape")
                .unwrap();
            let vertices = value_array(shape.get_field("Vertex Data"));
            let NifValue::Struct(vertex) = &vertices[0] else {
                panic!("expected vertex struct");
            };
            let indices: Vec<_> = value_array(vertex.get("Bone Indices"))
                .iter()
                .filter_map(value_usize)
                .collect();
            let weights = value_array(vertex.get("Bone Weights"));
            assert_eq!(indices, vec![0, 0, 0, 0]);
            assert_eq!(value_f64(weights.first()), Some(1.0));
            assert!(
                weights
                    .iter()
                    .skip(1)
                    .all(|value| value_f64(Some(value)) == Some(0.0))
            );
            assert!(
                report
                    .changes
                    .iter()
                    .any(|change| change.contains("folded 1 cloth skin bone"))
            );
        }
    }

    fn segmented_skin_nif(bone_names: &[&str], facegen: bool) -> NifFile {
        let mut nif = NifFile::default();
        let mut root = NifBlock::new(0, "NiNode");
        root.set_field(
            "Name",
            NifValue::String(
                if facegen {
                    "BSFaceGenNiNodeSkinned"
                } else {
                    "Root"
                }
                .to_string(),
            ),
        );

        let mut blocks = vec![root];
        let mut bone_refs = Vec::new();
        for (index, name) in bone_names.iter().enumerate() {
            let block_id = index + 1;
            let mut bone = NifBlock::new(block_id, "NiNode");
            bone.set_field("Name", NifValue::String((*name).to_string()));
            bone_refs.push(NifValue::Ref(block_id as i32));
            blocks.push(bone);
        }

        let skin_id = bone_names.len() + 1;
        let shape_id = skin_id + 1;
        let mut skin = NifBlock::new(skin_id, "BSSkin::Instance");
        skin.set_field("Bones", NifValue::Array(bone_refs));
        let mut shape = NifBlock::new(shape_id, "BSSubIndexTriShape");
        shape.set_field("Skin", NifValue::Ref(skin_id as i32));
        shape.set_field(
            "Segment Data",
            NifValue::Struct(IndexMap::from([(
                "Per Segment Data".to_string(),
                NifValue::Array(
                    [0, 1, 32]
                        .into_iter()
                        .map(segment_user_index_entry)
                        .collect(),
                ),
            )])),
        );
        blocks.push(skin);
        blocks.push(shape);
        nif.blocks = blocks;
        nif
    }

    fn segmented_test_shape(nif: &NifFile) -> &NifBlock {
        nif.blocks
            .iter()
            .find(|block| block.type_name == "BSSubIndexTriShape")
            .expect("shape")
    }

    fn segment_user_index_entry(user_index: u64) -> NifValue {
        NifValue::Struct(IndexMap::from([(
            "User Index".to_string(),
            NifValue::UInt(user_index),
        )]))
    }

    fn segment_user_indices(shape: &NifBlock) -> Vec<u64> {
        let Some(NifValue::Struct(fields)) = shape.get_field("Segment Data") else {
            return Vec::new();
        };
        let Some(NifValue::Array(entries)) = fields.get("Per Segment Data") else {
            return Vec::new();
        };
        entries
            .iter()
            .filter_map(|entry| match entry {
                NifValue::Struct(fields) => value_u64(fields.get("User Index")),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn facegen_head_texture_set_binds_the_npcs_own_msn_and_s() {
        let face = r"textures\Actors\Character\FaceCustomization\SeventySix.esm\001B3281";
        let strings = |paths: &[&str]| {
            NifValue::Array(
                paths
                    .iter()
                    .map(|p| NifValue::String((*p).to_string()))
                    .collect(),
            )
        };
        let mut facegen = NifBlock::new(0, "NiNode");
        facegen.set_field(
            "Name",
            NifValue::String("BSFaceGenNiNodeSkinned".to_string()),
        );
        let mut head = NifBlock::new(1, "BSShaderTextureSet");
        head.set_field(
            "Textures",
            strings(&[
                &format!("{face}_d.dds"),
                &format!("{face}_n.dds"),
                "",
                "",
                "",
                "",
                "",
                r"textures\Actors\Character\BaseHumanMale\BaseMaleHead_s.dds",
                "",
                "",
            ]),
        );
        let hair_paths = [
            r"textures\Actors\Character\Hair\HairLong01_d.dds",
            r"textures\Actors\Character\Hair\HairLong01_n.dds",
        ];
        let mut hair = NifBlock::new(2, "BSShaderTextureSet");
        hair.set_field("Textures", strings(&hair_paths));
        let mut nif = NifFile::default();
        nif.blocks.extend([facegen, head, hair]);

        normalize_facegen_head_texture_sets(&mut nif, &mut ConvertFileReport::default());

        let slots = value_array(nif.get_block(1).unwrap().get_field("Textures"));
        let slot = |i: usize| match &slots[i] {
            NifValue::String(s) => s.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(slot(0), format!("{face}_d.dds"));
        assert_eq!(slot(1), format!("{face}_msn.dds"));
        assert_eq!(slot(7), format!("{face}_s.dds"));
        assert_eq!(
            value_array(nif.get_block(2).unwrap().get_field("Textures")),
            value_array(Some(&strings(&hair_paths)))
        );
    }

    #[test]
    fn facegen_hair_shaders_match_vanilla() {
        {
            fn shader_block(id: usize, flags1: u64) -> NifBlock {
                let mut b = NifBlock::new(id, "BSLightingShaderProperty");
                b.set_field("Shader Type", NifValue::UInt(BSLSP_SHADER_TYPE_HAIR_TINT));
                b.set_field("Shader Flags 1", NifValue::UInt(flags1));
                b.set_field("Shader Flags 2", NifValue::UInt(SLSF2_VERTEX_COLORS as u64));
                b
            }
            let mut nif = NifFile::default();
            let mut root = NifBlock::new(0, "NiNode");
            root.set_field("Name", NifValue::String("Root".to_string()));
            let mut facegen = NifBlock::new(1, "NiNode");
            facegen.set_field(
                "Name",
                NifValue::String("BSFaceGenNiNodeSkinned".to_string()),
            );

            let mut hair = NifBlock::new(2, "BSSubIndexTriShape");
            hair.set_field("Shader Property", NifValue::Ref(4));
            hair.set_field("Alpha Property", NifValue::Ref(6));
            let mut hairline = NifBlock::new(3, "BSSubIndexTriShape");
            hairline.set_field("Shader Property", NifValue::Ref(7));

            let mut hair_shader = shader_block(4, SLSF1_HAIR | SLSF1_SKINNED);
            hair_shader.set_field("Texture Set", NifValue::Ref(5));

            let mut texset = NifBlock::new(5, "BSShaderTextureSet");
            texset.set_field(
                "Textures",
                NifValue::Array(vec![
                    NifValue::String(
                        r"textures\Actors\Character\Hair\HairLong01Grayscale_d.dds".into(),
                    ),
                    NifValue::String(r"textures\Actors\Character\Hair\HairLong01_n.dds".into()),
                    NifValue::String(String::new()),
                    NifValue::String(
                        r"textures\Actors\Character\Hair\HairColor_LGrad_g.dds".into(),
                    ),
                    NifValue::String(String::new()),
                    NifValue::String(String::new()),
                    NifValue::String(String::new()),
                    NifValue::String(r"textures\Actors\Character\Hair\HairDefault_s.dds".into()),
                    NifValue::String(String::new()),
                    NifValue::String(String::new()),
                ]),
            );

            let mut alpha = NifBlock::new(6, "NiAlphaProperty");
            alpha.set_field("Threshold", NifValue::UInt(168));

            let hairline_shader = shader_block(7, SLSF1_HAIR | SLSF1_DECAL);

            nif.blocks.extend([
                root,
                facegen,
                hair,
                hairline,
                hair_shader,
                texset,
                alpha,
                hairline_shader,
            ]);

            let mut report = ConvertFileReport::default();
            normalize_facegen_hair_shaders(&mut nif, &mut report);

            let sh = nif.get_block(4).unwrap();
            assert_eq!(
                value_u64(sh.get_field("Shader Type")),
                Some(BSLSP_SHADER_TYPE_GLOW)
            );
            let f1 = value_u64(sh.get_field("Shader Flags 1")).unwrap();
            assert!(f1 & SLSF1_SPECULAR != 0 && f1 & SLSF1_OWN_EMIT != 0 && f1 & SLSF1_HAIR != 0);
            let f2 = value_u64(sh.get_field("Shader Flags 2")).unwrap();
            assert!(f2 & SLSF2_GLOW_MAP != 0 && f2 & SLSF2_TRANSFORM_CHANGED != 0);

            let tex = value_array(nif.get_block(5).unwrap().get_field("Textures"));
            let slot = |i: usize| match &tex[i] {
                NifValue::String(s) => s.clone(),
                _ => String::new(),
            };
            assert_eq!(
                slot(3),
                r"textures\Actors\Character\Hair\HairColor_LGrad_d.dds"
            );
            assert_eq!(slot(2), r"textures\Actors\Character\Hair\HairLong01_f.dds");
            assert_eq!(slot(7), r"textures\Actors\Character\Hair\HairLong01_s.dds");

            assert_eq!(
                value_u64(nif.get_block(6).unwrap().get_field("Threshold")),
                Some(FO4_HAIR_ALPHA_THRESHOLD)
            );

            assert_eq!(
                value_u64(nif.get_block(7).unwrap().get_field("Shader Type")),
                Some(BSLSP_SHADER_TYPE_HAIR_TINT)
            );
        }

        {
            fn hair_nif(textures: [&str; 10]) -> NifFile {
                let mut nif = NifFile::default();
                let mut facegen = NifBlock::new(0, "NiNode");
                facegen.set_field(
                    "Name",
                    NifValue::String("BSFaceGenNiNodeSkinned".to_string()),
                );
                let mut hair = NifBlock::new(1, "BSSubIndexTriShape");
                hair.set_field("Shader Property", NifValue::Ref(2));
                hair.set_field("Alpha Property", NifValue::Ref(4));
                let mut shader = NifBlock::new(2, "BSLightingShaderProperty");
                shader.set_field("Shader Type", NifValue::UInt(BSLSP_SHADER_TYPE_HAIR_TINT));
                shader.set_field("Shader Flags 1", NifValue::UInt(SLSF1_HAIR | SLSF1_SKINNED));
                shader.set_field("Shader Flags 2", NifValue::UInt(SLSF2_VERTEX_COLORS as u64));
                shader.set_field("Texture Set", NifValue::Ref(3));
                let mut texset = NifBlock::new(3, "BSShaderTextureSet");
                texset.set_field(
                    "Textures",
                    NifValue::Array(
                        textures
                            .iter()
                            .map(|path| NifValue::String(path.to_string()))
                            .collect(),
                    ),
                );
                let alpha = NifBlock::new(4, "NiAlphaProperty");
                nif.blocks.extend([facegen, hair, shader, texset, alpha]);
                nif
            }
            fn slots(nif: &NifFile) -> Vec<String> {
                value_array(nif.get_block(3).unwrap().get_field("Textures"))
                    .into_iter()
                    .map(|value| match value {
                        NifValue::String(path) => path,
                        _ => String::new(),
                    })
                    .collect()
            }
            const DIR: &str = r"textures\Actors\Character\Hair\";

            let mut curly = hair_nif([
                r"textures\Actors\Character\Hair\HairCurly_d.dds",
                r"textures\Actors\Character\Hair\HairCurly_n.dds",
                r"textures\Actors\Character\Hair\HairCurly_f.dds",
                r"textures\Actors\Character\Hair\HairColor_LGrad_g.dds",
                "",
                "",
                "",
                r"textures\Actors\Character\Hair\HairDefault_s.dds",
                "",
                "",
            ]);
            normalize_facegen_hair_shaders(&mut curly, &mut ConvertFileReport::default());
            let shader = curly.get_block(2).unwrap();
            assert_eq!(
                value_u64(shader.get_field("Shader Type")),
                Some(BSLSP_SHADER_TYPE_DEFAULT)
            );
            let f1 = value_u64(shader.get_field("Shader Flags 1")).unwrap();
            assert!(
                f1 & SLSF1_HAIR == 0 && f1 & SLSF1_CAST_SHADOWS != 0 && f1 & SLSF1_OWN_EMIT != 0
            );
            let f2 = value_u64(shader.get_field("Shader Flags 2")).unwrap();
            assert!(f2 & SLSF2_GLOW_MAP == 0);
            assert!(f2 & SLSF2_ANISOTROPIC_LIGHTING != 0 && f2 & SLSF2_ZBUFFER_WRITE as u64 != 0);
            let curly_slots = slots(&curly);
            assert_eq!(curly_slots[2], "");
            assert_eq!(curly_slots[3], format!("{DIR}HairColor_LGrad_d.dds"));
            assert_eq!(curly_slots[7], format!("{DIR}HairCurly_s.dds"));
            assert_eq!(
                value_u64(curly.get_block(4).unwrap().get_field("Threshold")),
                Some(FO4_DEFAULT_HAIR_ALPHA_THRESHOLD)
            );

            let mut short = hair_nif([
                r"textures\Actors\Character\Hair\HairShort01Grayscale_g.dds",
                r"textures\Actors\Character\Hair\HairShort01_n.dds",
                "",
                r"textures\Actors\Character\Hair\HairColor_LGrad_g.dds",
                "",
                "",
                "",
                "",
                "",
                "",
            ]);
            normalize_facegen_hair_shaders(&mut short, &mut ConvertFileReport::default());
            assert_eq!(
                value_u64(short.get_block(2).unwrap().get_field("Shader Type")),
                Some(BSLSP_SHADER_TYPE_GLOW)
            );
            let short_slots = slots(&short);
            assert_eq!(short_slots[0], format!("{DIR}HairShort01Grayscale_d.dds"));
            assert_eq!(short_slots[2], format!("{DIR}HairShort01_f.dds"));
            assert_eq!(short_slots[7], format!("{DIR}Hair03_s.dds"));

            let mut part = hair_nif([
                r"textures\Actors\Character\Hair\HairCurly2_d.dds",
                "",
                "",
                r"textures\Actors\Character\Hair\HairColor_LGrad_d.dds",
                "",
                "",
                "",
                r"textures\Actors\Character\Hair\HairCurly_s.dds",
                "",
                "",
            ]);
            normalize_facegen_hair_shaders(&mut part, &mut ConvertFileReport::default());
            assert_eq!(
                value_u64(part.get_block(2).unwrap().get_field("Shader Type")),
                Some(BSLSP_SHADER_TYPE_HAIR_TINT)
            );

            let mut beard = hair_nif([
                r"textures\Actors\Character\Hair\FacialHair02_d.dds",
                r"textures\Actors\Character\Hair\FacialHair02_n.dds",
                r"textures\Actors\Character\Hair\FacialHair02_f.dds",
                r"textures\Actors\Character\Hair\HairColor_LGrad_g.dds",
                "",
                "",
                "",
                "",
                "",
                "",
            ]);
            normalize_facegen_hair_shaders(&mut beard, &mut ConvertFileReport::default());
            let shader = beard.get_block(2).unwrap();
            assert_eq!(
                value_u64(shader.get_field("Shader Type")),
                Some(BSLSP_SHADER_TYPE_DEFAULT)
            );
            let f2 = value_u64(shader.get_field("Shader Flags 2")).unwrap();
            assert!(f2 & SLSF2_ANISOTROPIC_LIGHTING == 0 && f2 & SLSF2_GLOW_MAP == 0);
            let beard_slots = slots(&beard);
            assert_eq!(beard_slots[2], "");
            assert_eq!(beard_slots[7], format!("{DIR}FacialHair02_s.dds"));
        }
    }

    #[test]
    fn fo76_tint_and_water_shaders_flatten_to_fo4() {
        let mut nif = NifFile::default();
        let mut water = NifBlock::new(0, "BSWaterShaderProperty");
        water.set_field("Num SF1", NifValue::UInt(2));
        water.set_field(
            "SF1",
            NifValue::Array(vec![NifValue::UInt(1740048692), NifValue::UInt(3166356979)]),
        );
        water.set_field("Num SF2", NifValue::UInt(1));
        water.set_field("SF2", NifValue::Array(vec![NifValue::UInt(2893749418)]));
        water.set_field("UV Offset", tex_coord([0.0, 0.0]));
        water.set_field("UV Scale", tex_coord([1.0, 1.0]));
        water.set_field("Water Shader Flags", NifValue::UInt(FO4_WATER_SHADER_FLAGS));
        water.remainder = vec![1, 2, 3, 4];
        nif.blocks.push(water);

        let mut report = ConvertFileReport::default();
        flatten_fo76_water_shader(&mut nif, &mut report);

        let water = &nif.blocks[0];
        assert_eq!(
            value_u64(water.get_field("Shader Flags 1")),
            Some(FO4_WATER_SHADER_FLAGS_1)
        );
        assert_eq!(
            value_u64(water.get_field("Shader Flags 2")),
            Some(FO4_WATER_SHADER_FLAGS_2)
        );
        assert_eq!(
            value_u64(water.get_field("Water Shader Flags")),
            Some(FO4_WATER_SHADER_FLAGS)
        );
        assert!(water.get_field("SF1").is_none());
        assert!(water.get_field("SF2").is_none());
        assert!(water.remainder.is_empty());
        assert!(report.changes.iter().any(|change| {
            change.contains("BSWaterShaderProperty") && change.contains("dropped 3")
        }));

        let mut nif = NifFile::default();
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field("Shader Type", NifValue::UInt(BSLSP_SHADER_TYPE_SKIN_TINT));
        shader.set_field("Shader Flags 1", NifValue::UInt(SLSF1_HAIR));
        shader.set_field("Wetness", default_fo4_wetness());
        shader.set_field("Hair Tint Color", NifValue::Color3([0.25, 0.5, 0.75]));
        shader.set_field("Skin Tint Color", NifValue::Color3([1.0, 1.0, 1.0]));
        shader.set_field("Skin Tint Alpha", NifValue::Float(1.0));
        nif.blocks.push(shader);

        let mut report = ConvertFileReport::default();
        ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);

        let shader = &nif.blocks[0];
        assert_eq!(
            value_u64(shader.get_field("Shader Type")),
            Some(BSLSP_SHADER_TYPE_HAIR_TINT)
        );
        match shader.get_field("Hair Tint Color") {
            Some(NifValue::Color3(color)) => assert_eq!(*color, [0.25, 0.5, 0.75]),
            other => panic!("expected preserved Hair Tint Color, got {other:?}"),
        }
        assert!(shader.get_field("Skin Tint Color").is_none());
        assert!(shader.get_field("Skin Tint Alpha").is_none());
        assert!(
            report
                .changes
                .iter()
                .any(|change| { change.contains("normalized FO76 hair tint shader type") })
        );

        let mut nif = NifFile::default();
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field("Shader Type", NifValue::UInt(BSLSP_SHADER_TYPE_SKIN_TINT));
        shader.set_field("Wetness", default_fo4_wetness());
        nif.blocks.push(shader);

        let mut report = ConvertFileReport::default();
        ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);

        let shader = &nif.blocks[0];
        assert_eq!(
            value_u64(shader.get_field("Shader Type")),
            Some(BSLSP_SHADER_TYPE_SKIN_TINT)
        );
        assert!(shader.get_field("Hair Tint Color").is_none());
        assert!(shader.get_field("Skin Tint Color").is_some());
        assert!(shader.get_field("Skin Tint Alpha").is_some());

        {
            // FO76 facegen shapes use BSShaderType155 (no Parallax slot): face = 3, skin tint = 4 with a Color4 tint.
            // FO4 needs 4/5 plus Color3 + Skin Tint Alpha or the writer drops the tint.
            let mut nif = NifFile::default();

            let mut face = NifBlock::new(0, "BSLightingShaderProperty");
            let mut face_spd: IndexMap<String, NifValue> = IndexMap::new();
            face_spd.insert("Shader Type".into(), NifValue::UInt(3));
            face.set_field("Shader Property Data", NifValue::Struct(face_spd));
            nif.blocks.push(face);

            let mut skin = NifBlock::new(1, "BSLightingShaderProperty");
            let mut skin_spd: IndexMap<String, NifValue> = IndexMap::new();
            skin_spd.insert("Shader Type".into(), NifValue::UInt(4));
            skin_spd.insert(
                "Skin Tint Color".into(),
                NifValue::Color4([0.9, 0.8, 0.7, 1.0]),
            );
            skin.set_field("Shader Property Data", NifValue::Struct(skin_spd));
            nif.blocks.push(skin);

            let mut report = ConvertFileReport::default();
            flatten_fo76_lighting_shader(&mut nif, &mut report);

            assert_eq!(value_u64(nif.blocks[0].get_field("Shader Type")), Some(4));
            assert!(nif.blocks[0].get_field("Skin Tint Color").is_none());
            assert_eq!(
                value_u64(nif.blocks[1].get_field("Shader Type")),
                Some(BSLSP_SHADER_TYPE_SKIN_TINT)
            );
            match nif.blocks[1].get_field("Skin Tint Color") {
                Some(NifValue::Color3(color)) => assert_eq!(*color, [0.9, 0.8, 0.7]),
                other => panic!("expected Color3 skin tint, got {other:?}"),
            }
            assert_eq!(
                value_f64(nif.blocks[1].get_field("Skin Tint Alpha")),
                Some(1.0)
            );
        }

        let mut nif = NifFile::default();
        for (id, fo76_type) in [(0, 5u64), (1, 12u64)] {
            let mut shader = NifBlock::new(id, "BSLightingShaderProperty");
            let mut spd: IndexMap<String, NifValue> = IndexMap::new();
            spd.insert("Shader Type".into(), NifValue::UInt(fo76_type));
            shader.set_field("Shader Property Data", NifValue::Struct(spd));
            nif.blocks.push(shader);
        }

        let mut report = ConvertFileReport::default();
        flatten_fo76_lighting_shader(&mut nif, &mut report);

        assert_eq!(
            value_u64(nif.blocks[0].get_field("Shader Type")),
            Some(BSLSP_SHADER_TYPE_HAIR_TINT)
        );
        assert_eq!(value_u64(nif.blocks[1].get_field("Shader Type")), Some(16));
        assert!(
            report
                .changes
                .iter()
                .any(|change| change.contains("renumbered 2 FO76 shader type(s)"))
        );
    }

    #[test]
    fn shader_type_conditional_fields() {
        // FO76 skin/hair shaders flatten to Shader Type 5 without the FO4 Skin Tint Color/Alpha trailing fields.
        // FO4 reads those 16 bytes for type 5 regardless, so they must be present or the engine desyncs.
        let mut block = NifBlock::new(0, "BSLightingShaderProperty");
        block.set_field("Shader Type", NifValue::UInt(BSLSP_SHADER_TYPE_SKIN_TINT));
        block.set_field("Wetness", default_fo4_wetness());

        ensure_fo4_lighting_shader_tail_fields(&mut block);

        match block.get_field("Skin Tint Color") {
            Some(NifValue::Color3(c)) => assert_eq!(*c, [1.0, 1.0, 1.0]),
            _ => panic!("type 5 shader missing Skin Tint Color"),
        }
        assert_eq!(value_f64(block.get_field("Skin Tint Alpha")), Some(1.0));

        let mut block = NifBlock::new(0, "BSLightingShaderProperty");
        block.set_field("Shader Type", NifValue::UInt(BSLSP_SHADER_TYPE_HAIR_TINT));
        block.set_field("Wetness", default_fo4_wetness());

        ensure_fo4_lighting_shader_tail_fields(&mut block);

        match block.get_field("Hair Tint Color") {
            Some(NifValue::Color3(c)) => assert_eq!(*c, [1.0, 1.0, 1.0]),
            _ => panic!("type 6 shader missing Hair Tint Color"),
        }

        let mut block = NifBlock::new(0, "BSLightingShaderProperty");
        block.set_field("Shader Type", NifValue::UInt(1));
        block.set_field("Wetness", default_fo4_wetness());

        ensure_fo4_lighting_shader_tail_fields(&mut block);

        assert_eq!(
            value_f64(block.get_field("Environment Map Scale")),
            Some(1.0)
        );
        assert!(block.get_field("Use Screen Space Reflections").is_some());
        assert!(block.get_field("Wetness Control: Use SSR").is_some());

        let mut block = NifBlock::new(0, "BSLightingShaderProperty");
        block.set_field("Shader Type", NifValue::UInt(0));
        block.set_field("Wetness", default_fo4_wetness());

        ensure_fo4_lighting_shader_tail_fields(&mut block);

        assert!(block.get_field("Skin Tint Color").is_none());
        assert!(block.get_field("Hair Tint Color").is_none());
        assert!(block.get_field("Environment Map Scale").is_none());
    }

    #[test]
    fn multi_body_placement_uses_baked_geometry_unless_articulated() {
        {
            // Shape vertices reaching `install_fo4_np_collision_system` are already world/NIF-baked, so an unconstrained assembly
            // keeps `BodyMeta.position` at origin; copying the source body transform would double-apply the offset. Two bodies at
            // distinct offsets must keep them in the rebuilt blob while the body frame stays at origin.
            use havok_native::collision::extract_preview_meshes_from_blob;

            fn box_at(center_x: f32) -> Vec<[f32; 3]> {
                let mut v = Vec::with_capacity(8);
                for &x in &[-0.5_f32, 0.5] {
                    for &y in &[-0.5_f32, 0.5] {
                        for &z in &[-0.5_f32, 0.5] {
                            v.push([x + center_x, y, z]);
                        }
                    }
                }
                v
            }

            let mut nif = NifFile::new("fo4");
            let left_parent = nif.add_block("NiNode", None);
            let right_parent = nif.add_block("NiNode", None);

            let entries = vec![
                CollisionPlanEntry {
                    static_variant: false,
                    source_collision_id: 10,
                    source_system_id: 100,
                    source_parent_id: left_parent,
                    source_parent_name: "LeftBox".to_string(),
                    parent_id: left_parent,
                    parent_name: "LeftBox".to_string(),
                    planned: PlannedCollisionBody {
                        source_body_id: 0,
                        route: CollisionRoute::SourcePolytope,
                        layer: 1,
                        material_crc: None,
                        shape: MultiBodyShape::Polytope {
                            vertices: box_at(0.0),
                        },
                    },
                    source: None,
                    source_metadata: SourceBodyMetadata::default(),
                    nif_collision_intent: NifCollisionIntent::default(),
                    in_multi_body_assembly: false,
                    body_mass: None,
                    mass_distribution: None,
                },
                CollisionPlanEntry {
                    static_variant: false,
                    source_collision_id: 11,
                    source_system_id: 101,
                    source_parent_id: right_parent,
                    source_parent_name: "RightBox".to_string(),
                    parent_id: right_parent,
                    parent_name: "RightBox".to_string(),
                    planned: PlannedCollisionBody {
                        source_body_id: 1,
                        route: CollisionRoute::SourcePolytope,
                        layer: 1,
                        material_crc: None,
                        shape: MultiBodyShape::Polytope {
                            vertices: box_at(5.0),
                        },
                    },
                    source: None,
                    source_metadata: SourceBodyMetadata::default(),
                    nif_collision_intent: NifCollisionIntent::default(),
                    in_multi_body_assembly: false,
                    body_mass: None,
                    mass_distribution: None,
                },
            ];

            let installed = install_fo4_np_collision_system(&mut nif, &entries, None)
                .expect("install collision");
            assert_eq!(installed, 2);

            let physics = nif
                .blocks
                .iter()
                .find(|block| block.type_name == "bhkPhysicsSystem")
                .expect("physics system block");
            let blob = crate::cloth::byte_array_to_bytes(
                physics.get_field("Binary Data").expect("binary data"),
            )
            .expect("blob bytes");

            let center_x = |body_id: usize| -> f32 {
                let meshes = extract_preview_meshes_from_blob(&blob, 1.0, Some(body_id))
                    .expect("preview meshes");
                let xs: Vec<f32> = meshes
                    .iter()
                    .flat_map(|mesh| mesh.vertices.iter().map(|v| v[0]))
                    .collect();
                assert!(!xs.is_empty(), "body {body_id} produced no geometry");
                let lo = xs.iter().cloned().fold(f32::INFINITY, f32::min);
                let hi = xs.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
                (lo + hi) / 2.0
            };

            let left_x = center_x(0);
            let right_x = center_x(1);
            assert!(
                left_x.abs() < 0.25,
                "left body geometry must stay at X≈0, got {left_x}"
            );
            assert!(
                (right_x - 5.0).abs() < 0.25,
                "right body geometry must stay at its baked X≈5 offset, got {right_x}"
            );
            assert!(
                (right_x - left_x) > 4.0,
                "the two bodies must remain distinctly placed by their baked geometry \
                 alone (no body transform applied); separation was {}",
                right_x - left_x
            );
        }

        let metadata = SourceBodyMetadata {
            position: Some([1.0, 2.0, 3.0, 4.0]),
            orientation: Some([0.1, 0.2, 0.3, 0.9]),
            ..SourceBodyMetadata::default()
        };

        assert_eq!(
            np_collision_body_frame(metadata, true),
            ([1.0, 2.0, 3.0, 4.0], [0.1, 0.2, 0.3, 0.9])
        );
        assert_eq!(
            np_collision_body_frame(metadata, false),
            ([0.0; 4], [0.0, 0.0, 0.0, 1.0])
        );
    }

    #[test]
    fn grouped_install_mirrors_source_physics_system_partitioning() {
        // A SCOL-style NIF: two source systems (a stairs piece with its layer-31 helper, and an unrelated member) must come out
        // as two output physics systems, with per-group Body IDs restarting at 0, which FO4's stair-helper binding requires.
        fn unit_box() -> Vec<[f32; 3]> {
            let mut v = Vec::with_capacity(8);
            for &x in &[-0.5_f32, 0.5] {
                for &y in &[-0.5_f32, 0.5] {
                    for &z in &[-0.5_f32, 0.5] {
                        v.push([x, y, z]);
                    }
                }
            }
            v
        }
        fn entry(
            source_system_id: usize,
            parent_id: usize,
            layer: u8,
            source_body_id: usize,
        ) -> CollisionPlanEntry {
            CollisionPlanEntry {
                static_variant: false,
                source_collision_id: source_system_id,
                source_system_id,
                source_parent_id: parent_id,
                source_parent_name: String::new(),
                parent_id,
                parent_name: String::new(),
                planned: PlannedCollisionBody {
                    source_body_id,
                    route: CollisionRoute::SourcePolytope,
                    layer,
                    material_crc: None,
                    shape: MultiBodyShape::Polytope {
                        vertices: unit_box(),
                    },
                },
                source: None,
                source_metadata: SourceBodyMetadata::default(),
                nif_collision_intent: NifCollisionIntent::default(),
                in_multi_body_assembly: true,
                body_mass: None,
                mass_distribution: None,
            }
        }

        let mut nif = NifFile::new("fo4");
        let steps_node = nif.add_block("NiNode", None);
        let helper_node = nif.add_block("NiNode", None);
        let other_node = nif.add_block("NiNode", None);

        let mut entries = vec![
            entry(50, steps_node, 1, 0),
            entry(50, helper_node, 31, 1),
            entry(60, other_node, 1, 0),
        ];

        let installed = install_fo4_np_collision_systems_grouped(&mut nif, &mut entries)
            .expect("grouped install");
        assert_eq!(installed, 3);

        let systems: Vec<usize> = nif
            .blocks
            .iter()
            .filter(|block| block.type_name == "bhkPhysicsSystem")
            .map(|block| block.block_id)
            .collect();
        assert_eq!(systems.len(), 2, "one output system per source system");

        let mut wiring = Vec::new();
        for block in &nif.blocks {
            if block.type_name == "bhkNPCollisionObject" {
                let target = block.get_field("Target").and_then(value_usize).unwrap();
                let body_id = block.get_field("Body ID").and_then(value_usize).unwrap();
                let data = match block.get_field("Data") {
                    Some(NifValue::Ref(id)) => *id as usize,
                    other => panic!("unexpected Data field {other:?}"),
                };
                wiring.push((target, data, body_id));
            }
        }
        wiring.sort();
        assert_eq!(wiring.len(), 3);
        let (steps_sys, helper_sys, other_sys) = (wiring[0].1, wiring[1].1, wiring[2].1);
        assert_eq!(
            steps_sys, helper_sys,
            "steps and helper must share ONE system"
        );
        assert_ne!(
            steps_sys, other_sys,
            "the unrelated member must get its own system"
        );
        assert_eq!(wiring[0].2, 0, "steps body id");
        assert_eq!(wiring[1].2, 1, "helper body id");
        assert_eq!(wiring[2].2, 0, "other member restarts at body id 0");
    }

    #[test]
    fn grouped_install_rolls_back_partial_output_on_late_group_failure() {
        fn entry(
            source_system_id: usize,
            parent_id: usize,
            shape: MultiBodyShape,
        ) -> CollisionPlanEntry {
            CollisionPlanEntry {
                static_variant: false,
                source_collision_id: source_system_id,
                source_system_id,
                source_parent_id: parent_id,
                source_parent_name: String::new(),
                parent_id,
                parent_name: String::new(),
                planned: PlannedCollisionBody {
                    source_body_id: 0,
                    route: CollisionRoute::SourcePolytope,
                    layer: 1,
                    material_crc: None,
                    shape,
                },
                source: None,
                source_metadata: SourceBodyMetadata::default(),
                nif_collision_intent: NifCollisionIntent::default(),
                in_multi_body_assembly: true,
                body_mass: None,
                mass_distribution: None,
            }
        }

        let cube = vec![
            [-0.5, -0.5, -0.5],
            [0.5, -0.5, -0.5],
            [-0.5, 0.5, -0.5],
            [0.5, 0.5, -0.5],
            [-0.5, -0.5, 0.5],
            [0.5, -0.5, 0.5],
            [-0.5, 0.5, 0.5],
            [0.5, 0.5, 0.5],
        ];
        let mut nif = NifFile::new("fo4");
        let first_parent = nif.add_block("NiNode", None);
        let second_parent = nif.add_block("NiNode", None);
        let third_parent = nif.add_block("NiNode", None);
        for parent_id in [first_parent, second_parent, third_parent] {
            nif.blocks[parent_id].set_field("Collision Object", NifValue::Ref(-1));
        }
        let initial_block_count = nif.blocks.len();
        let mut entries = vec![
            entry(
                10,
                first_parent,
                MultiBodyShape::Polytope {
                    vertices: cube.clone(),
                },
            ),
            entry(
                20,
                second_parent,
                MultiBodyShape::Polytope {
                    vertices: cube.clone(),
                },
            ),
            entry(
                20,
                third_parent,
                MultiBodyShape::CompressedMesh {
                    vertices: cube,
                    triangles: vec![[0, 1, 2]],
                },
            ),
        ];

        let error = install_fo4_np_collision_systems_grouped(&mut nif, &mut entries)
            .expect_err("the second group has invalid polytope-before-mesh order");

        assert!(error.contains("body order violation"), "{error}");
        assert_eq!(nif.blocks.len(), initial_block_count);
        assert!(nif.blocks.iter().all(|block| {
            !matches!(
                block.type_name.as_str(),
                "bhkNPCollisionObject" | "bhkPhysicsSystem"
            )
        }));
        for parent_id in [first_parent, second_parent, third_parent] {
            assert_eq!(
                field_ref(&nif.blocks[parent_id], "Collision Object"),
                Some(-1)
            );
        }
    }

    fn texture_set_block(block_id: usize) -> NifBlock {
        let mut block = NifBlock::new(block_id, "BSShaderTextureSet");
        let mut textures = vec![NifValue::String(String::new()); 15];
        textures[0] = NifValue::String("Landscape/Plants/Bramble01_d.dds".to_owned());
        textures[1] = NifValue::String("Landscape/Plants/Bramble01_n.dds".to_owned());
        textures[9] = NifValue::String("Landscape/Plants/Bramble01_r.dds".to_owned());
        textures[10] = NifValue::String("Landscape/Plants/Bramble01_l.dds".to_owned());
        block.set_field("Num Textures", NifValue::UInt(15));
        block.set_field("Textures", NifValue::Array(textures));
        block
    }

    fn vault_texture_set_block(block_id: usize) -> NifBlock {
        let mut block = NifBlock::new(block_id, "BSShaderTextureSet");
        let mut textures = vec![NifValue::String(String::new()); 15];
        textures[0] = NifValue::String("Interiors/Vault/Vault76Concrete01_d.dds".to_owned());
        textures[1] = NifValue::String("Interiors/Vault/Vault76Concrete01_n.dds".to_owned());
        textures[9] = NifValue::String("Interiors/Vault/Vault76Concrete01_r.dds".to_owned());
        block.set_field("Num Textures", NifValue::UInt(15));
        block.set_field("Textures", NifValue::Array(textures));
        block
    }

    fn lighting_shader_block(
        block_id: usize,
        texture_set_id: i32,
        flags1: u64,
        flags2: u64,
    ) -> NifBlock {
        let mut block = NifBlock::new(block_id, "BSLightingShaderProperty");
        block.set_field("Texture Set", NifValue::Ref(texture_set_id));
        block.set_field("Shader Flags 1", NifValue::UInt(flags1));
        block.set_field("Shader Flags 2", NifValue::UInt(flags2));
        block.set_field("Emissive Color", NifValue::Color3([0.0, 0.0, 0.0]));
        block.set_field("Emissive Multiple", NifValue::Float(1.0));
        block
    }

    fn texture_at(block: &NifBlock, index: usize) -> String {
        let textures = value_array(block.get_field("Textures"));
        match &textures[index] {
            NifValue::String(value) => value.clone(),
            _ => String::new(),
        }
    }

    fn bsvaluenode(block_id: usize, name: &str, value: i64) -> NifBlock {
        let mut block = NifBlock::new(block_id, "BSValueNode");
        block.set_field("Name", NifValue::String(name.to_string()));
        block.set_field("Value", NifValue::Int(value));
        block
    }

    fn block_name(block: &NifBlock) -> String {
        match block.get_field("Name") {
            Some(NifValue::String(value)) => value.clone(),
            _ => String::new(),
        }
    }

    fn block_value(block: &NifBlock) -> i64 {
        match block.get_field("Value") {
            Some(NifValue::Int(value)) => *value,
            _ => i64::MIN,
        }
    }

    #[test]
    fn addon_node_indices_are_parsed_and_patched() {
        assert_eq!(addon_node_index("AddOnNode078@#0"), Some((78, "078")));
        assert_eq!(addon_node_index("AddOnNode78"), Some((78, "78")));
        assert_eq!(addon_node_index("AddOnNode 1078"), Some((1078, "1078")));
        assert_eq!(
            addon_node_index("AddOnNode760001"),
            Some((760001, "760001"))
        );
        assert_eq!(addon_node_index("addonnode12@#3"), Some((12, "12")));
        assert_eq!(addon_node_index("NotANode"), None);
        assert_eq!(addon_node_index("AddOnNode"), None);

        let mut nif = NifFile::default();
        nif.blocks.push(bsvaluenode(0, "AddOnNode078@#0", 0));
        let mut report = ConvertFileReport::default();
        patch_addon_node_indices(&mut nif, &HashMap::new(), &mut report);
        assert_eq!(block_name(&nif.blocks[0]), "AddOnNode078@#0");
        assert_eq!(
            block_value(&nif.blocks[0]),
            78,
            "Value is restored from the AddOnNode name for unmapped nodes"
        );

        let mut nif = NifFile::default();
        nif.blocks.push(bsvaluenode(0, "AddOnNode078@#0", 78));
        let mut map: HashMap<i64, i64> = HashMap::new();
        map.insert(78, 760_001);
        let mut report = ConvertFileReport::default();
        patch_addon_node_indices(&mut nif, &map, &mut report);
        assert_eq!(block_name(&nif.blocks[0]), "AddOnNode760001@#0");
        assert_eq!(block_value(&nif.blocks[0]), 760_001);

        let mut nif = NifFile::default();
        nif.blocks.push(bsvaluenode(0, "AddOnNode78", 78));
        let mut report = ConvertFileReport::default();
        patch_addon_node_indices(&mut nif, &HashMap::new(), &mut report);
        assert_eq!(block_name(&nif.blocks[0]), "AddOnNode78");
        assert!(
            report.changes.is_empty(),
            "clean name must not be rewritten"
        );

        let old_name = "AddOnNode078@#0";
        let new_name = "AddOnNode760001@#0";
        let mut nif = NifFile::default();
        nif.blocks.push(bsvaluenode(0, old_name, 78));

        let mut sequence = NifBlock::new(1, "NiControllerSequence");
        sequence.set_field("Accum Root Name", NifValue::String(old_name.to_string()));
        sequence.set_field(
            "Controlled Blocks",
            NifValue::Array(vec![
                NifValue::Struct(IndexMap::from([(
                    "Node Name".to_string(),
                    NifValue::String(old_name.to_string()),
                )])),
                NifValue::Struct(IndexMap::from([(
                    "Node Name".to_string(),
                    NifValue::String("UnrelatedTarget".to_string()),
                )])),
            ]),
        );
        nif.blocks.push(sequence);

        let mut palette = NifBlock::new(2, "NiDefaultAVObjectPalette");
        palette.set_field(
            "Objs",
            NifValue::Array(vec![NifValue::Struct(IndexMap::from([
                ("Name".to_string(), NifValue::String(old_name.to_string())),
                ("AV Object".to_string(), NifValue::Ref(0)),
            ]))]),
        );
        nif.blocks.push(palette);

        let mut map = HashMap::new();
        map.insert(78, 760_001);
        let mut report = ConvertFileReport::default();
        patch_addon_node_indices(&mut nif, &map, &mut report);

        assert_eq!(block_name(&nif.blocks[0]), new_name);
        assert_eq!(
            string_field(&nif.blocks[1], "Accum Root Name").as_deref(),
            Some(new_name)
        );
        let Some(NifValue::Array(controlled)) = nif.blocks[1].get_field("Controlled Blocks") else {
            panic!("controlled blocks missing");
        };
        let controlled_names = controlled
            .iter()
            .map(|entry| match entry {
                NifValue::Struct(fields) => fields
                    .get("Node Name")
                    .and_then(nif_value_string)
                    .unwrap_or_default(),
                _ => "",
            })
            .collect::<Vec<_>>();
        assert_eq!(controlled_names, vec![new_name, "UnrelatedTarget"]);
        let Some(NifValue::Array(objects)) = nif.blocks[2].get_field("Objs") else {
            panic!("palette objects missing");
        };
        assert!(matches!(
            objects.first(),
            Some(NifValue::Struct(fields))
                if fields.get("Name").and_then(nif_value_string) == Some(new_name)
        ));
        assert!(report.changes.iter().any(|change| {
            change.contains("propagated add-on node renames to 3 animation name reference")
        }));

        let old_names = ["AddOnNode298", "AddOnNode298@#0", "AddOnNode298@#2"];
        let expected_names = [
            "AddOnNode760298",
            "AddOnNode760298@#0",
            "AddOnNode760298@#2",
        ];
        let mut nif = NifFile::default();
        for (block_id, name) in old_names.iter().enumerate() {
            nif.blocks.push(bsvaluenode(block_id, name, 298));
        }
        let mut sequence = NifBlock::new(3, "NiControllerSequence");
        sequence.set_field(
            "Controlled Blocks",
            NifValue::Array(
                old_names
                    .iter()
                    .map(|name| {
                        NifValue::Struct(IndexMap::from([(
                            "Node Name".to_string(),
                            NifValue::String((*name).to_string()),
                        )]))
                    })
                    .collect(),
            ),
        );
        nif.blocks.push(sequence);

        let mut map = HashMap::new();
        map.insert(298, 760_298);
        patch_addon_node_indices(&mut nif, &map, &mut ConvertFileReport::default());

        let names = nif.blocks[..3].iter().map(block_name).collect::<Vec<_>>();
        assert_eq!(names, expected_names);
        assert_eq!(names.iter().collect::<HashSet<_>>().len(), 3);
        let controlled_names = match nif.blocks[3].get_field("Controlled Blocks") {
            Some(NifValue::Array(entries)) => entries
                .iter()
                .map(|entry| match entry {
                    NifValue::Struct(fields) => fields
                        .get("Node Name")
                        .and_then(nif_value_string)
                        .unwrap_or_default(),
                    _ => "",
                })
                .collect::<Vec<_>>(),
            _ => panic!("controlled blocks missing"),
        };
        assert_eq!(controlled_names, expected_names);
    }

    #[test]
    fn same_game_keeps_byte_copy_behavior() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"same-game copy does not parse";
        for game in ["fo4", "fo76"] {
            let src = dir.path().join(format!("{game}-source.bin"));
            let dst = dir.path().join(format!("{game}-copy.bin"));
            std::fs::write(&src, bytes).unwrap();

            let report =
                convert_nif_file(&src, &dst, game, game, None, &ConvertFileOptions::default())
                    .unwrap();

            assert!(report.supported);
            assert_eq!(report.changes, vec!["Copied NIF without retargeting"]);
            assert_eq!(source_vfs::read(dst).unwrap(), bytes);
        }
    }

    #[test]
    fn remap_fo76_texture_slots_lighting_slot_follows_emission() {
        let mut nif = NifFile::default();
        nif.blocks.push(lighting_shader_block(0, 1, 0, 0));
        nif.blocks.push(texture_set_block(1));

        let mut report = ConvertFileReport::default();
        remap_fo76_texture_slots(&mut nif, &mut report);

        let texset = &nif.blocks[1];
        assert_eq!(texture_at(texset, 2), "");
        assert_eq!(texture_at(texset, 7), "Landscape/Plants/Bramble01_r.dds");
        assert_eq!(texture_at(texset, 9), "");
        assert!(
            report
                .changes
                .iter()
                .any(|change| change.contains("dropped non-emissive"))
        );

        let mut nif = NifFile::default();
        nif.blocks.push(lighting_shader_block(0, 1, 0, 1u64 << 6));
        nif.blocks.push(texture_set_block(1));

        let mut report = ConvertFileReport::default();
        remap_fo76_texture_slots(&mut nif, &mut report);

        let texset = &nif.blocks[1];
        assert_eq!(texture_at(texset, 2), "Landscape/Plants/Bramble01_l.dds");
        assert_eq!(texture_at(texset, 7), "Landscape/Plants/Bramble01_r.dds");
        assert_eq!(texture_at(texset, 9), "");
    }

    #[test]
    fn external_bgsm_shader_defaults_and_tail_fields() {
        {
            let mut block = NifBlock::new(0, "BSLightingShaderProperty");
            block.set_field("Rimlight Power", NifValue::Float(5.0));
            block.set_field(
                "Wetness",
                NifValue::Struct(IndexMap::from([
                    ("Spec Scale".to_string(), NifValue::Float(-1.0)),
                    ("Spec Power".to_string(), NifValue::Float(-1.0)),
                    ("Min Var".to_string(), NifValue::Float(-1.0)),
                    ("Fresnel Power".to_string(), NifValue::Float(-1.0)),
                ])),
            );

            assert!(ensure_fo4_lighting_shader_tail_fields(&mut block));
            assert!(block.get_field("Subsurface Rolloff").is_some());
            assert!(block.get_field("Rimlight Power").is_some());
            assert!(block.get_field("Backlight Power").is_some());
            let wetness = match block.get_field("Wetness") {
                Some(NifValue::Struct(fields)) => fields,
                other => panic!("expected wetness struct, got {other:?}"),
            };
            assert!(wetness.contains_key("Env Map Scale"));
            assert!(wetness.contains_key("Metalness"));
        }

        let mut nif = NifFile::default();
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field(
            "Name",
            NifValue::String(
                "Materials\\Interiors\\Vault\\Vault76ExteriorGearDoor04.BGSM".to_string(),
            ),
        );
        nif.blocks.push(shader);

        let mut report = ConvertFileReport::default();
        ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);

        let shader = &nif.blocks[0];
        assert_eq!(
            value_u64(shader.get_field("Shader Type")),
            Some(BSLSP_SHADER_TYPE_DEFAULT)
        );
        assert!(
            value_u64(shader.get_field("Shader Flags 1"))
                .is_some_and(|flags| flags & SLSF1_ENVIRONMENT_MAPPING == 0)
        );
        assert_eq!(value_f64(shader.get_field("Environment Map Scale")), None);
        assert!(shader.get_field("Use Screen Space Reflections").is_none());
        assert!(shader.fields.get("Wetness Control: Use SSR").is_none());

        let schema = NifSchema::from_generated();
        let mut nif = NifFile::new("fo4");
        let shader_id = nif.blocks.len();
        let mut shader = NifBlock::new(shader_id, "BSLightingShaderProperty");
        shader.set_field(
            "Name",
            NifValue::String(
                "Materials\\Interiors\\Vault\\Vault76ExteriorGearDoor04.BGSM".to_string(),
            ),
        );
        shader.set_field("Num Extra Data List", NifValue::UInt(0));
        shader.set_field("Extra Data List", NifValue::Array(Vec::new()));
        shader.set_field("Controller", NifValue::Ref(-1));
        nif.blocks.push(shader);
        nif.rebuild_header();

        let mut report = ConvertFileReport::default();
        ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
        assert_eq!(
            value_u64(nif.blocks[shader_id].get_field("Shader Type")),
            Some(BSLSP_SHADER_TYPE_DEFAULT)
        );
        assert!(
            nif.blocks[shader_id]
                .get_field("Use Screen Space Reflections")
                .is_none()
        );
        assert!(
            nif.blocks[shader_id]
                .fields
                .get("Wetness Control: Use SSR")
                .is_none()
        );
        NifWriter::write_to_bytes(&mut nif, &schema).expect("serialize envmap shader");

        let mut nif = NifFile::new("fo4");
        let mut source = NifBlock::new(99, "BSShaderPPLightingProperty");
        source.set_field(
            "Shader Flags",
            NifValue::Array(vec![
                NifValue::String("Specular".to_string()),
                NifValue::String("ZBuffer_Test".to_string()),
            ]),
        );
        source.set_field(
            "Shader Flags 2",
            NifValue::Array(vec![NifValue::String("ZBuffer_Write".to_string())]),
        );

        let shader_id = convert_pp_lighting(&mut nif, &source);
        nif.rebuild_header();
        let bytes = nif.to_bytes().expect("serialize pp-lighting shader");
        let reparsed = NifFile::from_bytes(&bytes, None).expect("reparse pp-lighting shader");
        let shader = reparsed.get_block(shader_id).expect("converted shader");

        assert_eq!(
            value_u64(shader.get_field("Shader Flags 1")),
            Some(SLSF1_SPECULAR | SLSF1_ZBUFFER_TEST)
        );
        assert_eq!(
            value_u64(shader.get_field("Shader Flags 2")),
            Some(SLSF2_ZBUFFER_WRITE as u64)
        );
        let Some(NifValue::Struct(uv_scale)) = shader.get_field("UV Scale") else {
            panic!("expected UV Scale");
        };
        assert_eq!(value_f64(uv_scale.get("u")), Some(1.0));
        assert_eq!(value_f64(uv_scale.get("v")), Some(1.0));
        assert_eq!(
            value_f64(shader.get_field("Rimlight Power")),
            Some(f32::MAX as f64)
        );
    }

    #[test]
    fn no_lighting_effect_keeps_authored_emissive_as_base_colour_and_scale() {
        let mut nif = NifFile::new("fnv");
        let shader = NifBlock::new(0, "BSShaderNoLightingProperty");
        let mut material = NifBlock::new(1, "NiMaterialProperty");
        let color = |r: f64, g: f64, b: f64| NifValue::Struct([("r".to_string(), NifValue::Float(r)), ("g".to_string(), NifValue::Float(g)), ("b".to_string(), NifValue::Float(b))].into_iter().collect());
        material.set_field("Emissive Color", color(1.0, 0.25, 0.0));
        material.set_field("Emissive Mult", NifValue::Float(7.5));
        material.set_field("Alpha", NifValue::Float(0.5));
        material.set_field("Emissive Mult", NifValue::Float(1.5));
        let dim_neon = convert_no_lighting_effect(&mut nif, &shader, Some(&material), false);
        let fields = &nif.blocks[dim_neon];
        assert_eq!(fields.get_field("Base Color"), Some(&NifValue::Color4([1.0, 0.25, 0.0, 0.5])));
        assert_eq!(fields.get_field("Base Color Scale"), Some(&NifValue::Float(1.5)));

        // Mult 15, flickered 14-15 by a controller on the scale: the colour takes the dimming, so colour x scale tops out at the
        // FO4 ceiling and the flicker survives.
        material.set_field("Emissive Mult", NifValue::Float(7.5));
        let neon = convert_no_lighting_effect(&mut nif, &shader, Some(&material), false);
        let fields = &nif.blocks[neon];
        assert_eq!(fields.get_field("Base Color"), Some(&NifValue::Color4([2.0 / 7.5, 0.25 * 2.0 / 7.5, 0.0, 0.5])));
        assert_eq!(fields.get_field("Base Color Scale"), Some(&NifValue::Float(7.5)));

        // Black emissive is unauthored: a mult alone (sky planes author 7) must not scale it.
        material.set_field("Emissive Color", color(0.0, 0.0, 0.0));
        let sky = convert_no_lighting_effect(&mut nif, &shader, Some(&material), false);
        assert_eq!(nif.blocks[sky].get_field("Base Color Scale"), Some(&NifValue::Float(1.0)));
        assert_eq!(nif.blocks[sky].get_field("Base Color"), Some(&NifValue::Color4([1.0, 1.0, 1.0, 0.5])));
    }

    #[test]
    fn no_lighting_effect_drops_the_reflection_it_names_no_cubemap_for() {
        let mut nif = NifFile::new("fnv");
        let mut shader = NifBlock::new(0, "BSShaderNoLightingProperty");
        shader.set_field("Shader Flags", NifValue::UInt(SLSF1_SPECULAR | SLSF1_ENVIRONMENT_MAPPING | SLSF1_ZBUFFER_TEST));
        let effect = convert_no_lighting_effect(&mut nif, &shader, None, false);
        let effect = &nif.blocks[effect];
        assert_eq!(string_field(effect, "Env Map Texture").as_deref(), Some(""));
        for field in ["Shader Flags 1", "Shader Flags 1:FO4"] {
            assert_eq!(value_u64(effect.fields.get(field)), Some(SLSF1_SPECULAR | SLSF1_ZBUFFER_TEST), "{field}");
        }
    }

    #[test]
    fn oblivion_emissive_particle_colors_use_the_unlit_effect_shader() {
        let mut nif = NifFile::new("oblivion");
        assert!(should_defer_legacy_source_rig_ragdoll(&nif, "oblivion", "fo4", crate::skin::LegacySkinPolicy::PreserveSourceRig));
        assert!(!should_defer_legacy_source_rig_ragdoll(&nif, "fnv", "fo4", crate::skin::LegacySkinPolicy::PreserveSourceRig));
        let texture = nif.add_block("NiSourceTexture", None);
        nif.blocks[texture].set_field("File Name", NifValue::String("textures/ghost.dds".into()));
        let shader = nif.add_block("NiTexturingProperty", None);
        nif.blocks[shader].set_field("Base Texture", NifValue::Struct([("Source".into(), NifValue::Ref(texture as i32))].into_iter().collect()));
        let colors = nif.add_block("NiVertexColorProperty", None);
        nif.blocks[colors].set_field("Vertex Mode", NifValue::UInt(1));
        nif.blocks[colors].set_field("Lighting Mode", NifValue::UInt(0));
        let particles = nif.add_block("NiParticleSystem", None);
        nif.blocks[particles].set_field("Properties", NifValue::Array(vec![NifValue::Ref(shader as i32), NifValue::Ref(colors as i32)]));
        let depth = nif.add_block("NiZBufferProperty", None);
        nif.blocks[depth].set_field("Flags", NifValue::UInt(1));
        nif.blocks[depth].set_field("Function", NifValue::UInt(3));
        let parent = nif.add_block("NiNode", None);
        nif.blocks[parent].set_field("Children", NifValue::Array(vec![NifValue::Ref(particles as i32)]));
        nif.blocks[parent].set_field("Properties", NifValue::Array(vec![NifValue::Ref(depth as i32)]));
        let mut unsupported = nif.clone();
        unsupported.blocks[colors].set_field("Lighting Mode", NifValue::UInt(1));
        assert!(crate::tes_shield::prepare_oblivion(&mut unsupported, true, None).is_err());
        let material = unsupported.add_block("NiMaterialProperty", None);
        let black = NifValue::Struct(["r", "g", "b"].map(|channel| (channel.to_string(), NifValue::Float(0.0))).into_iter().collect());
        unsupported.blocks[material].set_field("Ambient Color", black.clone());
        unsupported.blocks[material].set_field("Diffuse Color", black);
        unsupported.blocks[particles].set_field("Properties", NifValue::Array(vec![NifValue::Ref(shader as i32), NifValue::Ref(colors as i32), NifValue::Ref(material as i32)]));
        let mut unlit = unsupported.clone();
        crate::tes_shield::prepare_oblivion(&mut unlit, true, None).unwrap();
        assert_eq!(unlit.blocks[shader].type_name, "BSShaderNoLightingProperty");
        unsupported.blocks[material].set_field("Diffuse Color", NifValue::Color3([1.0; 3]));
        assert!(crate::tes_shield::prepare_oblivion(&mut unsupported, true, None).is_err());
        crate::tes_shield::prepare_oblivion(&mut nif, true, None).unwrap();
        assert!(!nif.blocks.iter().any(|block| block.type_name == "NiZBufferProperty"));
        assert_eq!(nif.blocks[shader].type_name, "BSShaderNoLightingProperty");
        let source = nif.blocks[shader].clone();
        let output = convert_no_lighting_effect(&mut nif, &source, None, true);
        let effect = &nif.blocks[output];
        assert_eq!(effect.type_name, "BSEffectShaderProperty");
        assert_eq!(string_field(effect, "Source Texture").as_deref(), Some("textures/ghost.dds"));
        assert_ne!(value_u64(effect.get_field("Shader Flags 2")).unwrap() & SLSF2_VERTEX_COLORS as u64, 0);
        assert_ne!(value_u64(effect.get_field("Shader Flags 1")).unwrap() & SLSF1_VERTEX_ALPHA, 0);
        assert_ne!(value_u64(effect.get_field("Shader Flags 1")).unwrap() & SLSF1_ZBUFFER_TEST, 0);
        assert_eq!(value_u64(effect.get_field("Shader Flags 2")).unwrap() & SLSF2_ZBUFFER_WRITE as u64, 0);
    }

    #[test]
    fn oblivion_bs_keyframe_controller_leaves_with_its_keyframe_data() {
        let mut nif = NifFile::new("oblivion");
        let bone = nif.add_block("NiNode", None);
        nif.header.footer_roots = vec![bone as i32];
        let controller = nif.add_block("BSKeyframeController", None);
        let (data, data_2) = (nif.add_block("NiKeyframeData", None), nif.add_block("NiKeyframeData", None));
        nif.blocks[controller].set_field("Target", NifValue::Ref(bone as i32));
        nif.blocks[controller].set_field("Data", NifValue::Ref(data as i32));
        nif.blocks[controller].set_field("Data 2", NifValue::Ref(data_2 as i32));
        nif.blocks[bone].set_field("Controller", NifValue::Ref(controller as i32));
        let mut report = ConvertFileReport::default();
        detach_legacy_blocks_without_fo4_equivalent(&mut nif, &mut report);
        prune_unreachable_legacy_blocks(&mut nif, &mut report);
        assert_eq!(nif.blocks.iter().map(|block| block.type_name.as_str()).collect::<Vec<_>>(), ["NiNode"]);
        assert_eq!(nif.blocks[0].get_field("Controller"), Some(&NifValue::Ref(-1)));
    }

    #[test]
    fn oblivion_additive_lit_emissive_colors_keep_their_per_vertex_glow_on_the_effect_shader() {
        let mut nif = NifFile::new("oblivion");
        let texture = nif.add_block("NiSourceTexture", None);
        nif.blocks[texture].set_field("File Name", NifValue::String("textures/landscape/landscapewater.dds".into()));
        let shader = nif.add_block("NiTexturingProperty", None);
        nif.blocks[shader].set_field("Base Texture", NifValue::Struct([("Source".into(), NifValue::Ref(texture as i32))].into_iter().collect()));
        let colors = nif.add_block("NiVertexColorProperty", None);
        nif.blocks[colors].set_field("Vertex Mode", NifValue::String("VERT_MODE_SRC_EMISSIVE".into()));
        nif.blocks[colors].set_field("Lighting Mode", NifValue::String("LIGHT_MODE_EMI_AMB_DIF".into()));
        let material = nif.add_block("NiMaterialProperty", None);
        nif.blocks[material].set_field("Ambient Color", NifValue::Color3([1.0; 3]));
        nif.blocks[material].set_field("Diffuse Color", NifValue::Color3([1.0; 3]));
        let alpha = nif.add_block("NiAlphaProperty", None);
        let shape = nif.add_block("NiTriStrips", None);
        nif.blocks[shape].set_field("Properties", NifValue::Array([shader, colors, material, alpha].map(|id| NifValue::Ref(id as i32)).to_vec()));
        let mut blended = nif.clone();
        // SRC_ALPHA / INV_SRC_ALPHA darkens what is behind it: the lit term can't be dropped there.
        blended.blocks[alpha].set_field("Flags", NifValue::UInt(237));
        assert!(crate::tes_shield::prepare_oblivion(&mut blended, true, None).is_err());
        nif.blocks[alpha].set_field("Flags", NifValue::UInt(4109));
        crate::tes_shield::prepare_oblivion(&mut nif, true, None).unwrap();
        assert_eq!(nif.blocks[shader].type_name, "BSShaderNoLightingProperty");
        let source = nif.blocks[shader].clone();
        let output = convert_no_lighting_effect(&mut nif, &source, None, true);
        let effect = &nif.blocks[output];
        assert_eq!(effect.type_name, "BSEffectShaderProperty");
        assert_ne!(value_u64(effect.get_field("Shader Flags 2")).unwrap() & SLSF2_VERTEX_COLORS as u64, 0);
        assert_eq!(effect.get_field("Base Color Scale"), Some(&NifValue::Float(1.0)));
    }

    #[test]
    fn legacy_additive_glows_move_their_alpha_test_onto_the_gamma_curve_without_a_palette() {
        let mut nif = NifFile::new("fo4");
        let effect = |nif: &mut NifFile, alpha_flags: u64| {
            let fields = effect_shader_fields(String::new(), NifValue::Ref(-1));
            let shader = nif.add_block("BSEffectShaderProperty", Some(fields));
            nif.blocks[shader].set_field("Source Texture", NifValue::String(r"textures\effects\FXPartTinyGlowy.dds".into()));
            let alpha = nif.add_block("NiAlphaProperty", None);
            nif.blocks[alpha].set_field("Flags", NifValue::UInt(alpha_flags));
            nif.blocks[alpha].set_field("Threshold", NifValue::UInt(1));
            let shape = nif.add_block("BSTriShape", None);
            nif.blocks[shape].set_field("Shader Property", NifValue::Ref(shader as i32));
            nif.blocks[shape].set_field("Alpha Property", NifValue::Ref(alpha as i32));
            (shader, alpha)
        };
        let (additive, additive_alpha) = effect(&mut nif, 4621);
        let (blended, blended_alpha) = effect(&mut nif, 4333);
        let flags_before = nif.blocks[additive].get_field("Shader Flags 1").cloned();
        let mut report = ConvertFileReport::default();
        lower_legacy_additive_alpha_test_thresholds(&mut nif, &mut report);

        assert_eq!(string_field(&nif.blocks[additive], "Greyscale Texture").as_deref(), Some(""));
        assert_eq!(nif.blocks[additive].get_field("Shader Flags 1").cloned(), flags_before);
        assert_eq!(value_u64(nif.blocks[additive_alpha].get_field("Threshold")), Some(0));
        assert_eq!(value_u64(nif.blocks[blended_alpha].get_field("Threshold")), Some(1));
        assert_eq!(string_field(&nif.blocks[blended], "Greyscale Texture").as_deref(), Some(""));
    }

    #[test]
    fn oblivion_glow_layer_selects_the_fo4_glow_technique() {
        let mut nif = NifFile::new("oblivion");
        let texture = nif.add_block("NiSourceTexture", None);
        nif.blocks[texture].set_field("File Name", NifValue::String("textures/eyes.dds".into()));
        let shader = nif.add_block("NiTexturingProperty", None);
        let descriptor = NifValue::Struct([("Source".into(), NifValue::Ref(texture as i32)), ("Clamp Mode".into(), NifValue::UInt(3))].into_iter().collect());
        nif.blocks[shader].set_field("Base Texture", descriptor.clone());
        nif.blocks[shader].set_field("Has Glow Texture", NifValue::Bool(true));
        nif.blocks[shader].set_field("Glow Texture", descriptor);
        crate::tes_shield::prepare_oblivion(&mut nif, true, None).unwrap();
        let source = nif.blocks[shader].clone();
        let output = convert_pp_lighting(&mut nif, &source);
        let shader = &nif.blocks[output];
        assert_eq!(value_u64(shader.get_field("Shader Type")), Some(BSLSP_SHADER_TYPE_GLOW));
        assert_ne!(value_u64(shader.get_field("Shader Flags 1")).unwrap() & SLSF1_OWN_EMIT, 0);
        assert_ne!(value_u64(shader.get_field("Shader Flags 2")).unwrap() & SLSF2_GLOW_MAP, 0);
        let set = field_ref(shader, "Texture Set").unwrap() as usize;
        assert_eq!(value_array(nif.blocks[set].get_field("Textures"))[2], NifValue::String("textures/eyes.dds".into()));
    }

    #[test]
    fn oblivion_bump_layer_normal_map_fills_the_normal_slot() {
        let mut nif = NifFile::new("oblivion");
        let source = |nif: &mut NifFile, path: &str| {
            let texture = nif.add_block("NiSourceTexture", None);
            nif.blocks[texture].set_field("File Name", NifValue::String(path.into()));
            NifValue::Struct([("Source".into(), NifValue::Ref(texture as i32))].into_iter().collect())
        };
        let shader = nif.add_block("NiTexturingProperty", None);
        let base = source(&mut nif, "textures/clutter/rug01.dds");
        let bump = source(&mut nif, "textures/clutter/RugFringe01_n.dds");
        let dark = source(&mut nif, "textures/clutter/rug01.dds");
        nif.blocks[shader].set_field("Base Texture", base);
        nif.blocks[shader].set_field("Has Bump Map Texture", NifValue::Bool(true));
        nif.blocks[shader].set_field("Bump Map Texture", bump);
        let mut darkened = nif.clone();
        darkened.blocks[shader].set_field("Has Dark Texture", NifValue::Bool(true));
        darkened.blocks[shader].set_field("Dark Texture", dark.clone());
        let bakes = crate::tes_shield::prepare_oblivion(&mut darkened, true, None).unwrap();
        let baked = "textures/clutter/rug01_rug01_fo4dark.dds";
        assert_eq!(bakes, vec![DarkBake { texture: baked.into(), base: "textures/clutter/rug01.dds".into(), dark: "textures/clutter/rug01.dds".into() }]);
        let set = field_ref(&darkened.blocks[shader], "Texture Set").unwrap() as usize;
        let textures = value_array(darkened.blocks[set].get_field("Textures"));
        assert_eq!(textures[..2], [NifValue::String(baked.into()), NifValue::String("textures/clutter/RugFringe01_n.dds".into())]);

        let mut lone = nif.clone();
        lone.blocks[shader].fields.shift_remove("Base Texture");
        lone.blocks[shader].fields.shift_remove("Has Bump Map Texture");
        lone.blocks[shader].set_field("Has Dark Texture", NifValue::Bool(true));
        lone.blocks[shader].set_field("Dark Texture", dark);
        assert!(crate::tes_shield::prepare_oblivion(&mut lone, true, None).unwrap().is_empty());
        let set = field_ref(&lone.blocks[shader], "Texture Set").unwrap() as usize;
        assert_eq!(value_array(lone.blocks[set].get_field("Textures"))[0], NifValue::String("textures/clutter/rug01.dds".into()));

        assert!(crate::tes_shield::prepare_oblivion(&mut nif, true, None).unwrap().is_empty());
        let set = field_ref(&nif.blocks[shader], "Texture Set").unwrap() as usize;
        assert_eq!(value_array(nif.blocks[set].get_field("Textures"))[1], NifValue::String("textures/clutter/RugFringe01_n.dds".into()));
    }

    #[test]
    fn oblivion_face_parts_adopt_their_texturing_once_and_fnv_parts_are_left_alone() {
        let hair = |game: &str| {
            let mut nif = NifFile::new(game);
            let texture = nif.add_block("NiSourceTexture", None);
            nif.blocks[texture].set_field("File Name", NifValue::String("textures\\characters\\hair\\Argonian.dds".into()));
            let shader = nif.add_block("NiTexturingProperty", None);
            nif.blocks[shader].set_field("Base Texture", NifValue::Struct([("Source".into(), NifValue::Ref(texture as i32))].into_iter().collect()));
            (nif, shader)
        };
        let (mut oblivion, shader) = hair("oblivion");
        adopt_oblivion_face_materials(&mut oblivion).unwrap();
        assert_eq!(oblivion.blocks[shader].type_name, "BSShaderPPLightingProperty");
        let set = field_ref(&oblivion.blocks[shader], "Texture Set").unwrap() as usize;
        assert_eq!(value_array(oblivion.blocks[set].get_field("Textures"))[0], NifValue::String("textures\\characters\\hair\\Argonian.dds".into()));
        let adopted = oblivion.blocks.len();
        adopt_oblivion_face_materials(&mut oblivion).unwrap();
        assert_eq!(oblivion.blocks.len(), adopted);

        let (mut fnv, shader) = hair("fnv");
        adopt_oblivion_face_materials(&mut fnv).unwrap();
        assert_eq!(fnv.blocks[shader].type_name, "NiTexturingProperty");
    }

    #[test]
    fn oblivion_skin_in_a_garment_takes_the_wearers_skin_tint() {
        let shader_type = |material: &str, skinned: bool| {
            let mut nif = NifFile::new("oblivion");
            let texture = nif.add_block("NiSourceTexture", None);
            nif.blocks[texture].set_field("File Name", NifValue::String("textures/characters/imperial/male/handmale.dds".into()));
            let shader = nif.add_block("NiTexturingProperty", None);
            nif.blocks[shader].set_field("Base Texture", NifValue::Struct([("Source".into(), NifValue::Ref(texture as i32))].into_iter().collect()));
            let property = nif.add_block("NiMaterialProperty", None);
            nif.blocks[property].set_field("Name", NifValue::String(material.into()));
            let skin = nif.add_block("NiSkinInstance", None);
            let shape = nif.add_block("NiTriShape", None);
            nif.blocks[shape].set_field("Properties", NifValue::Array([shader, property].map(|id| NifValue::Ref(id as i32)).to_vec()));
            nif.blocks[shape].set_field("Skin Instance", NifValue::Ref(if skinned { skin as i32 } else { -1 }));
            crate::tes_shield::prepare_oblivion(&mut nif, false, None).unwrap();
            let source = nif.blocks[shader].clone();
            let lit = convert_pp_lighting(&mut nif, &source);
            value_u64(nif.blocks[lit].get_field("Shader Type"))
        };
        assert_eq!(shader_type("skin", true), Some(BSLSP_SHADER_TYPE_SKIN_TINT));
        assert_eq!(shader_type("Skin", true), Some(BSLSP_SHADER_TYPE_SKIN_TINT), "vanilla spells it both ways");
        assert_eq!(shader_type("Pants", true), Some(0), "cloth keeps its own colour");
        assert_eq!(shader_type("skin", false), Some(0), "a severed finger has no wearer");
    }

    #[test]
    fn oblivion_shapes_sharing_one_texturing_each_get_their_own_shader() {
        let mut nif = NifFile::new("oblivion");
        let texture = nif.add_block("NiSourceTexture", None);
        nif.blocks[texture].set_field("File Name", NifValue::String("textures/rock.dds".into()));
        let uv = |u: f64, v: f64| NifValue::Struct([("u".into(), NifValue::Float(u)), ("v".into(), NifValue::Float(v))].into_iter().collect());
        let key = NifValue::Struct([("Value".into(), NifValue::Float(0.25))].into_iter().collect());
        let data = nif.add_block("NiFloatData", None);
        nif.blocks[data].set_field("Data", NifValue::Struct([("Keys".into(), NifValue::Array(vec![key]))].into_iter().collect()));
        let interpolator = nif.add_block("NiFloatInterpolator", None);
        nif.blocks[interpolator].set_field("Data", NifValue::Ref(data as i32));
        let scroll = nif.add_block("NiTextureTransformController", None);
        nif.blocks[scroll].set_field("Operation", NifValue::String("TT_TRANSLATE_U".into()));
        nif.blocks[scroll].set_field("Interpolator", NifValue::Ref(interpolator as i32));
        let shader = nif.add_block("NiTexturingProperty", None);
        nif.blocks[shader].set_field("Controller", NifValue::Ref(scroll as i32));
        nif.blocks[shader].set_field("Base Texture", NifValue::Struct([
            ("Source".into(), NifValue::Ref(texture as i32)),
            ("Has Texture Transform".into(), NifValue::Bool(true)),
            ("Translation".into(), uv(0.0, 0.0)),
            ("Scale".into(), uv(4.0, 4.0)),
            ("Transform Method".into(), NifValue::UInt(1)),
            ("Center".into(), uv(0.0, 0.0)),
        ].into_iter().collect()));
        let depth = nif.add_block("NiZBufferProperty", None);
        nif.blocks[depth].set_field("Flags", NifValue::UInt(1));
        nif.blocks[depth].set_field("Function", NifValue::UInt(3));
        for (name, properties) in [("Rock:0", vec![shader]), ("Rock:1", vec![shader]), ("NoWrite", vec![shader, depth])] {
            let shape = nif.add_block("NiTriShape", None);
            nif.blocks[shape].set_field("Name", NifValue::String(name.into()));
            nif.blocks[shape].set_field("Properties", NifValue::Array(properties.into_iter().map(|id| NifValue::Ref(id as i32)).collect()));
        }
        crate::tes_shield::prepare_oblivion(&mut nif, true, None).unwrap();
        // Removing the NiZBufferProperty renumbers blocks, so the shapes are found by type.
        let shapes: Vec<_> = nif.blocks.iter().filter(|block| block.type_name == "NiTriShape").collect();
        let depth_write = |shape: &NifBlock| {
            let shader = &nif.blocks[value_array(shape.get_field("Properties"))[0].as_i64() as usize];
            assert_eq!(shader.type_name, "BSShaderPPLightingProperty");
            value_u64(shader.get_field("Shader Flags 2")).unwrap() & 1
        };
        assert_eq!(shapes.iter().map(|shape| depth_write(shape)).collect::<Vec<_>>(), [1, 1, 0]);
        let shaders = shapes.iter().map(|shape| value_array(shape.get_field("Properties"))[0].as_i64()).collect::<HashSet<_>>();
        assert_eq!(shaders.len(), 3);
        // The shared scroll knows every shape and its keys are scaled once.
        assert_eq!(legacy_controller_shapes(&nif.blocks[scroll]), ["Rock:0", "Rock:1", "NoWrite"]);
        let Some(NifValue::Struct(data)) = nif.blocks[data].get_field("Data") else { panic!("scroll keys") };
        assert_eq!(value_array(data.get("Keys"))[0], NifValue::Struct([("Value".into(), NifValue::Float(1.0))].into_iter().collect()));
    }

    #[test]
    fn oblivion_texture_transform_becomes_fo4_uv_offset_and_scale() {
        let uv = |u: f64, v: f64| NifValue::Struct([("u".into(), NifValue::Float(u)), ("v".into(), NifValue::Float(v))].into_iter().collect());
        let mut nif = NifFile::new("oblivion");
        let texture = nif.add_block("NiSourceTexture", None);
        nif.blocks[texture].set_field("File Name", NifValue::String("textures/water.dds".into()));
        let shader = nif.add_block("NiTexturingProperty", None);
        let descriptor = |rotation: f64| NifValue::Struct([
            ("Source".into(), NifValue::Ref(texture as i32)),
            ("Has Texture Transform".into(), NifValue::Bool(true)),
            ("Translation".into(), uv(0.0, 0.25)),
            ("Scale".into(), uv(2.0, 4.0)),
            ("Rotation".into(), NifValue::Float(rotation)),
            ("Transform Method".into(), NifValue::UInt(1)),
            ("Center".into(), uv(0.5, 0.5)),
        ].into_iter().collect());
        let mut rotated = nif.clone();
        rotated.blocks[shader].set_field("Base Texture", descriptor(0.5));
        assert_eq!(crate::tes_shield::prepare_oblivion(&mut rotated, true, None).unwrap_err(), "Oblivion texture transform rotation is unsupported");
        let mut flipped = nif.clone();
        flipped.blocks[shader].set_field("Base Texture", descriptor(std::f64::consts::PI));
        crate::tes_shield::prepare_oblivion(&mut flipped, true, None).unwrap();
        assert_eq!(flipped.blocks[shader].get_field("UV Scale"), Some(&uv(-2.0, -4.0)));
        assert_eq!(flipped.blocks[shader].get_field("UV Offset"), Some(&uv(1.5, 1.5)));
        nif.blocks[shader].set_field("Base Texture", descriptor(0.0));
        crate::tes_shield::prepare_oblivion(&mut nif, true, None).unwrap();
        let source = nif.blocks[shader].clone();
        let output = convert_pp_lighting(&mut nif, &source);
        // uv' = C + S * (uv + T - C)
        assert_eq!(nif.blocks[output].get_field("UV Offset"), Some(&uv(-0.5, -0.5)));
        assert_eq!(nif.blocks[output].get_field("UV Scale"), Some(&uv(2.0, 4.0)));
    }

    #[test]
    fn legacy_skin_shader_takes_the_fo4_skin_tint_path() {
        let mut nif = NifFile::new("fo4");
        let mut source = NifBlock::new(99, "BSShaderPPLightingProperty");
        source.set_field("Shader Type", NifValue::UInt(14));
        source.set_field(
            "Shader Flags",
            NifValue::Array(["Specular", "Skinned", "FaceGen", "ZBuffer_Test"].map(|f| NifValue::String(f.to_string())).to_vec()),
        );
        let shader_id = convert_pp_lighting(&mut nif, &source);
        nif.rebuild_header();
        let bytes = nif.to_bytes().expect("serialize skin shader");
        let reparsed = NifFile::from_bytes(&bytes, None).expect("reparse skin shader");
        let shader = reparsed.get_block(shader_id).expect("converted shader");
        assert_eq!(value_u64(shader.get_field("Shader Type")), Some(BSLSP_SHADER_TYPE_SKIN_TINT));
        let flags = value_u64(shader.get_field("Shader Flags 1")).unwrap();
        assert_eq!(flags & (SLSF1_SKIN_TINT | SLSF1_FACE), SLSF1_SKIN_TINT, "Skin_Tint replaces Face");
        assert_eq!(value_f64(shader.get_field("Subsurface Rolloff")), Some(0.5));

        source.set_field("Shader Type", NifValue::UInt(1));
        let cloth = convert_pp_lighting(&mut nif, &source);
        assert_eq!(value_u64(nif.blocks[cloth].get_field("Shader Type")), Some(0));
    }

    #[test]
    fn grass_shaders_match_fo4_grass_render_state() {
        let mut nif = NifFile::default();
        nif.path = Some(PathBuf::from(
            "meshes\\Landscape\\Grass\\RiverRockGrassObj01.nif",
        ));
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field(
            "Name",
            NifValue::String("Materials\\Landscape\\Rocks\\RockRiverStones.BGSM".to_string()),
        );
        shader.set_field("Texture Set", NifValue::Ref(1));
        nif.blocks.push(shader);
        nif.blocks.push(vault_texture_set_block(1));

        let mut report = ConvertFileReport::default();
        ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
        normalize_external_bgsm_shader_data_with_overrides(
            &mut nif,
            None,
            &HashMap::new(),
            &mut report,
        );

        let shader = &nif.blocks[0];
        assert_eq!(
            value_u64(shader.get_field("Shader Type")),
            Some(BSLSP_SHADER_TYPE_DEFAULT)
        );
        assert!(
            value_u64(shader.get_field("Shader Flags 1"))
                .is_some_and(|flags| flags & SLSF1_ENVIRONMENT_MAPPING == 0)
        );
        assert_eq!(texture_at(&nif.blocks[1], 4), "");
        assert_eq!(value_f64(shader.get_field("Environment Map Scale")), None);

        let mut nif = NifFile::new("fnv");
        let mut source = NifBlock::new(0, "TallGrassShaderProperty");
        source.set_field(
            "File Name",
            NifValue::String("textures\\landscape\\grass\\GrassWastelandComp01.dds".into()),
        );

        let shader_id = convert_tall_grass(&mut nif, &source);
        let shader = nif.get_block(shader_id).expect("converted grass shader");

        assert_eq!(
            value_u64(shader.get_field("Shader Flags 1")),
            Some(FO4_TALL_GRASS_SHADER_FLAGS_1)
        );
        assert_eq!(
            value_u64(shader.get_field("Shader Flags 2")),
            Some(FO4_TALL_GRASS_SHADER_FLAGS_2)
        );
        assert_eq!(
            value_u64(shader.fields.get("Shader Flags 1:FO4")),
            Some(FO4_TALL_GRASS_SHADER_FLAGS_1)
        );
        assert_eq!(
            value_u64(shader.fields.get("Shader Flags 2:FO4")),
            Some(FO4_TALL_GRASS_SHADER_FLAGS_2)
        );
        assert_eq!(value_u64(shader.get_field("Texture Clamp Mode")), Some(0));
        let Some(NifValue::Struct(uv_scale)) = shader.get_field("UV Scale") else {
            panic!("expected UV Scale");
        };
        assert_eq!(value_f64(uv_scale.get("u")), Some(1.0));
        assert_eq!(value_f64(uv_scale.get("v")), Some(1.0));
        assert_eq!(value_f64(shader.get_field("Smoothness")), Some(0.282));
    }

    #[test]
    fn legacy_shared_material_written_before_shaders_sets_smoothness() {
        // One NiMaterialProperty (glossiness 30, black specular) ahead of every BSShaderPPLightingProperty, bound only through
        // each shape's property list.
        let mut nif = NifFile::new("fnv");
        let mut material = IndexMap::new();
        material.insert("Glossiness".to_string(), NifValue::Float(30.0));
        material.insert("Specular Color".to_string(), NifValue::Color3([0.0; 3]));
        let material_id = nif.add_block("NiMaterialProperty", Some(material));
        let shader_id = nif.add_block("BSShaderPPLightingProperty", Some(IndexMap::new()));
        let mut shape = IndexMap::new();
        shape.insert(
            "Properties".to_string(),
            NifValue::Array(vec![
                NifValue::Ref(shader_id as i32),
                NifValue::Ref(material_id as i32),
            ]),
        );
        let shape_id = nif.add_block("NiTriShape", Some(shape));

        stash_legacy_shader_materials(&mut nif);
        // The shape conversion drops the property list and renumbers blocks.
        nif.remove_blocks(&[shape_id]);
        legacy_shader_to_lighting(&mut nif, &mut ConvertFileReport::default());

        let shader = nif
            .blocks
            .iter()
            .find(|block| block.type_name == "BSLightingShaderProperty")
            .expect("converted lighting shader");
        let smoothness = value_f64(shader.get_field("Smoothness")).unwrap();
        assert!((smoothness * smoothness - (30f64.log2() - 1.0) / 10.0).abs() < 1e-6, "{smoothness}");
        assert_eq!(shader.get_field("Specular Color"), Some(&NifValue::Color3([1.0; 3])));
        assert!(nif.blocks.iter().all(|block| block.type_name != "NiMaterialProperty"));

        let mut bare = NifFile::new("fnv");
        let bare_id = bare.add_block("BSShaderPPLightingProperty", Some(IndexMap::new()));
        let source = bare.blocks[bare_id].clone();
        let lighting = convert_pp_lighting(&mut bare, &source);
        let smoothness = value_f64(bare.blocks[lighting].get_field("Smoothness")).unwrap();
        assert!((smoothness * smoothness - (10f64.log2() - 1.0) / 10.0).abs() < 1e-6, "{smoothness}");
    }

    fn write_glow_bgsm(dir: &Path, relative: &str, glowmap: bool) {
        let mut bgsm = materials_native::bgsm::BgsmData {
            EmitEnabled: glowmap,
            Glowmap: glowmap,
            ..Default::default()
        };
        bgsm.header.signature = materials_native::bgsm::BGSM_SIGNATURE;
        bgsm.header.version = 2;
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, materials_native::bgsm::write(&bgsm)).unwrap();
    }

    fn write_fo76_named_glow_bgsm(dir: &Path, relative: &str) {
        let mut bgsm = materials_native::bgsm::BgsmData {
            DiffuseTexture: "SetDressing/AutoDispenser/AutoDispenserAmmo_d.dds".to_owned(),
            NormalTexture: "SetDressing/AutoDispenser/AutoDispenserAmmo_n.dds".to_owned(),
            LightingTexture: Some("SetDressing/AutoDispenser/AutoDispenserAmmo_l.dds".to_owned()),
            EmitEnabled: true,
            EmittanceColor: Some([1.0, 0.9568628, 0.43529415]),
            EmittanceMult: 10.0,
            ..Default::default()
        };
        bgsm.header.signature = materials_native::bgsm::BGSM_SIGNATURE;
        bgsm.header.version = 20;
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, materials_native::bgsm::write(&bgsm)).unwrap();
    }

    fn write_fo76_ultracite_bgsm(dir: &Path, relative: &str) {
        let mut bgsm = materials_native::bgsm::BgsmData {
            DiffuseTexture: "Landscape/Plants/Mineral_Ultracite01_d.dds".to_owned(),
            NormalTexture: "Landscape/Plants/Mineral_Ultracite01_n.dds".to_owned(),
            LightingTexture: Some("Landscape/Plants/Mineral_Ultracite01_l.dds".to_owned()),
            EmitEnabled: true,
            EmittanceColor: Some([0.8196079, 0.854902, 0.17254902]),
            EmittanceMult: 3.0,
            ..Default::default()
        };
        bgsm.header.signature = materials_native::bgsm::BGSM_SIGNATURE;
        bgsm.header.version = 20;
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, materials_native::bgsm::write(&bgsm)).unwrap();
    }

    fn write_decal_bgsm(dir: &Path, relative: &str) {
        let mut bgsm = materials_native::bgsm::BgsmData::default();
        bgsm.header.signature = materials_native::bgsm::BGSM_SIGNATURE;
        bgsm.header.version = 2;
        bgsm.header.decal = true;
        bgsm.header.decal_nofade = true;
        bgsm.header.two_sided = true;
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, materials_native::bgsm::write(&bgsm)).unwrap();
    }

    fn write_emittance_bgsm(dir: &Path, relative: &str, emit_enabled: bool) {
        let mut bgsm = materials_native::bgsm::BgsmData {
            DiffuseTexture: "TestGlow/Board_d.dds".to_owned(),
            LightingTexture: Some("TestGlow/Board_l.dds".to_owned()),
            EmitEnabled: emit_enabled,
            ..Default::default()
        };
        bgsm.header.signature = materials_native::bgsm::BGSM_SIGNATURE;
        bgsm.header.version = 20;
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, materials_native::bgsm::write(&bgsm)).unwrap();
    }

    fn external_bgsm_emissive_controller_nif(material_name: &str) -> NifFile {
        let mut nif = external_bgsm_shader_nif(material_name);
        nif.blocks[0].set_field("Controller", NifValue::Ref(2));
        let mut controller = NifBlock::new(2, "BSLightingShaderPropertyColorController");
        controller.set_field("Next Controller", NifValue::Ref(-1));
        controller.set_field("Flags", NifValue::UInt(76));
        controller.set_field("Target", NifValue::Ref(0));
        controller.set_field("Interpolator", NifValue::Ref(3));
        // LSCC_EMISSIVE_COLOR; Specular Color is 0.
        controller.set_field("Controlled Color", NifValue::UInt(1));
        nif.blocks.push(controller);
        let mut interpolator = NifBlock::new(3, "NiPoint3Interpolator");
        interpolator.set_field("Value", NifValue::Vec3([f32::MIN; 3]));
        interpolator.set_field("Data", NifValue::Ref(4));
        nif.blocks.push(interpolator);
        nif.blocks.push(NifBlock::new(4, "NiPosData"));
        nif
    }

    #[test]
    fn negative_fo76_emissive_keys_clamp_to_black() {
        let mut nif = external_bgsm_emissive_controller_nif("Materials\\TestGlow\\Lamp.bgsm");
        let vector = |value: [f64; 3]| {
            NifValue::Struct(
                ["x", "y", "z"]
                    .into_iter()
                    .zip(value)
                    .map(|(axis, channel)| (axis.to_string(), NifValue::Float(channel)))
                    .collect(),
            )
        };
        let key = |value: [f64; 3]| {
            let mut key = IndexMap::new();
            key.insert("Time".to_string(), NifValue::Float(0.0));
            key.insert("Value".to_string(), vector(value));
            NifValue::Struct(key)
        };
        let mut data = IndexMap::new();
        data.insert(
            "Keys".to_string(),
            NifValue::Array(vec![key([0.0, -0.694, -1.0]), key([1.0, 0.306, 0.0])]),
        );
        nif.blocks[4].set_field("Data", NifValue::Struct(data));
        let mut report = ConvertFileReport::default();
        clamp_fo76_negative_emissive_keys(&mut nif, &mut report);
        let Some(NifValue::Struct(data)) = nif.blocks[4].get_field("Data") else { panic!("no data") };
        let Some(NifValue::Array(keys)) = data.get("Keys") else { panic!("no keys") };
        let values: Vec<_> = keys
            .iter()
            .map(|key| match key {
                NifValue::Struct(key) => key.get("Value").cloned(),
                _ => None,
            })
            .collect();
        assert_eq!(values, vec![Some(vector([0.0; 3])), Some(vector([1.0, 0.306, 0.0]))]);
        assert_eq!(nif.blocks[3].get_field("Value"), Some(&NifValue::Vec3([f32::MIN; 3])), "the unset sentinel stays");
    }

    #[test]
    fn external_bgsm_glow_and_decal_policies() {
        let dir = tempfile::tempdir().unwrap();
        write_emittance_bgsm(dir.path(), "materials/testglow/darkboard.bgsm", false);
        write_emittance_bgsm(dir.path(), "materials/effects/testglow/litboard.bgsm", true);
        write_emittance_bgsm(dir.path(), "materials/testglow/signboard.bgsm", true);

        // A white colour controller on an EmitEnabled=false material is dead data in FO76; FO4 has no such gate.
        let mut nif = external_bgsm_emissive_controller_nif("Materials\\TestGlow\\DarkBoard.bgsm");
        let mut report = ConvertFileReport::default();
        ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
        normalize_external_bgsm_shader_data_with_overrides(
            &mut nif,
            Some(dir.path()),
            &HashMap::new(),
            &mut report,
        );
        assert_eq!(
            nif.blocks[3].get_field("Value"),
            Some(&NifValue::Vec3([0.0; 3])),
            "dormant emissive interpolator must be pinned to black"
        );
        assert_eq!(
            field_ref(&nif.blocks[3], "Data"),
            Some(-1),
            "dormant emissive interpolator must stop reading its key data"
        );
        assert!(
            value_u64(nif.blocks[0].get_field("Shader Flags 1"))
                .is_some_and(|flags| flags & SLSF1_OWN_EMIT != 0),
            "neutralizing the controller must not disturb the Own_Emit baseline"
        );
        assert_eq!(
            nif.blocks.len(),
            5,
            "no blocks may be removed: renumbering desyncs NiControllerSequence arrays"
        );

        // A static FO76 material whose emittance the FO4 downgrade drops: its two-state activator's sequences keep keying white,
        // through a NiBlendPoint3Interpolator, and FO4 would draw the whole face white.
        let mut nif = external_bgsm_emissive_controller_nif("Materials\\TestGlow\\SignBoard.bgsm");
        nif.blocks[3] = NifBlock::new(3, "NiBlendPoint3Interpolator");
        let mut sequence_interpolator = NifBlock::new(5, "NiPoint3Interpolator");
        sequence_interpolator.set_field("Value", NifValue::Vec3([f32::MIN; 3]));
        sequence_interpolator.set_field("Data", NifValue::Ref(4));
        nif.blocks.push(sequence_interpolator);
        let mut sequence = NifBlock::new(6, "NiControllerSequence");
        let mut entry = IndexMap::new();
        entry.insert("Interpolator".to_string(), NifValue::Ref(5));
        entry.insert("Controller".to_string(), NifValue::Ref(2));
        sequence.set_field("Controlled Blocks", NifValue::Array(vec![NifValue::Struct(entry)]));
        nif.blocks.push(sequence);
        let mut report = ConvertFileReport::default();
        ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
        normalize_external_bgsm_shader_data_with_overrides(
            &mut nif,
            Some(dir.path()),
            &HashMap::new(),
            &mut report,
        );
        assert_eq!(nif.blocks[5].get_field("Value"), Some(&NifValue::Vec3([0.0; 3])));
        assert_eq!(
            field_ref(&nif.blocks[5], "Data"),
            Some(-1),
            "the sequence's emissive interpolator must be pinned to black"
        );

        // EmitEnabled=true on a path the downgrade keeps emitting: the animated colour is real.
        let mut nif =
            external_bgsm_emissive_controller_nif("Materials\\Effects\\TestGlow\\LitBoard.bgsm");
        let mut report = ConvertFileReport::default();
        ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
        normalize_external_bgsm_shader_data_with_overrides(
            &mut nif,
            Some(dir.path()),
            &HashMap::new(),
            &mut report,
        );
        assert_eq!(
            field_ref(&nif.blocks[3], "Data"),
            Some(4),
            "an emissive material must keep its animated colour"
        );

        {
            // Explicit glow material: Glow_Map flag set and slot 2 bound. FO76 LightingTexture-derived static-object
            // emission is disabled earlier in material downgrade, so this path is reserved for real glow materials.
            let dir = tempfile::tempdir().unwrap();
            write_glow_bgsm(&dir.path(), "materials/testglow/glowboard.bgsm", true);
            write_glow_bgsm(&dir.path(), "materials/testglow/plainboard.bgsm", false);

            let mut nif = external_bgsm_shader_nif("Materials\\TestGlow\\GlowBoard.bgsm");
            let mut report = ConvertFileReport::default();
            ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
            normalize_external_bgsm_shader_data_with_overrides(
                &mut nif,
                Some(dir.path()),
                &HashMap::new(),
                &mut report,
            );
            assert!(
                value_u64(nif.blocks[0].get_field("Shader Flags 2"))
                    .is_some_and(|flags| flags & SLSF2_GLOW_MAP != 0),
                "glow-emitting material must set the Glow_Map flag"
            );
            assert_eq!(
                value_u64(nif.blocks[0].get_field("Shader Type")),
                Some(BSLSP_SHADER_TYPE_GLOW),
                "glow-emitting material must use the Glow Shader type so FO4 selects \
                 the glow-map technique (Default type applies emittance unmasked)"
            );
            assert_eq!(
                texture_at(&nif.blocks[1], 2),
                "textures\\TestGlow\\Board_g.dds",
                "glow slot 2 must be bound to the diffuse-derived glow texture"
            );
            assert!(
                value_u64(nif.blocks[0].get_field("Shader Flags 1"))
                    .is_some_and(|flags| flags & SLSF1_OWN_EMIT != 0),
                "glow-emitting material must keep Own_Emit"
            );

            let mut nif = external_bgsm_shader_nif("Materials\\TestGlow\\PlainBoard.bgsm");
            let mut report = ConvertFileReport::default();
            ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
            normalize_external_bgsm_shader_data_with_overrides(
                &mut nif,
                Some(dir.path()),
                &HashMap::new(),
                &mut report,
            );
            assert!(
                value_u64(nif.blocks[0].get_field("Shader Flags 2"))
                    .is_some_and(|flags| flags & SLSF2_GLOW_MAP == 0),
                "non-glow material must not set the Glow_Map flag"
            );
            assert_eq!(
                value_u64(nif.blocks[0].get_field("Shader Type")),
                Some(BSLSP_SHADER_TYPE_DEFAULT),
                "non-glow material must stay the Default shader type"
            );
            assert_eq!(
                texture_at(&nif.blocks[1], 2),
                "",
                "non-glow material must not bind a glow texture"
            );
            assert!(
                value_u64(nif.blocks[0].get_field("Shader Flags 1"))
                    .is_some_and(|flags| flags & SLSF1_OWN_EMIT != 0),
                "non-glow external BGSM must retain FO4 Own_Emit"
            );

            let mut nif = external_bgsm_shader_nif("Materials\\TestGlow\\GlowBoard.bgsm");
            let mut report = ConvertFileReport::default();
            ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
            normalize_external_bgsm_shader_data_with_overrides(
                &mut nif,
                None,
                &HashMap::new(),
                &mut report,
            );
            assert!(
                value_u64(nif.blocks[0].get_field("Shader Flags 2"))
                    .is_some_and(|flags| flags & SLSF2_GLOW_MAP == 0),
                "without a source dir the Glow_Map flag must stay off"
            );
            assert_eq!(
                value_u64(nif.blocks[0].get_field("Shader Type")),
                Some(BSLSP_SHADER_TYPE_DEFAULT),
                "without a source dir the shader type must stay Default"
            );
            assert_eq!(texture_at(&nif.blocks[1], 2), "");
        }

        let dir = tempfile::tempdir().unwrap();
        write_fo76_named_glow_bgsm(
            dir.path(),
            "materials/setdressing/autodispenser/autodispenserammo_glow.bgsm",
        );

        let mut nif = external_bgsm_shader_nif(
            "Materials\\SetDressing\\AutoDispenser\\AutoDispenserAmmo_Glow.bgsm",
        );
        let mut report = ConvertFileReport::default();
        ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
        normalize_external_bgsm_shader_data_with_overrides(
            &mut nif,
            Some(dir.path()),
            &HashMap::new(),
            &mut report,
        );

        assert!(
            value_u64(nif.blocks[0].get_field("Shader Flags 2"))
                .is_some_and(|flags| flags & SLSF2_GLOW_MAP != 0)
        );
        assert_eq!(
            value_u64(nif.blocks[0].get_field("Shader Type")),
            Some(BSLSP_SHADER_TYPE_GLOW)
        );
        assert_eq!(
            texture_at(&nif.blocks[1], 2).to_ascii_lowercase(),
            "textures\\setdressing\\autodispenser\\autodispenserammo_g.dds"
        );

        let dir = tempfile::tempdir().unwrap();
        write_fo76_ultracite_bgsm(
            dir.path(),
            "materials/landscape/plants/mineral_ultracite01.bgsm",
        );

        let mut nif =
            external_bgsm_shader_nif("Materials\\Landscape\\Plants\\Mineral_Ultracite01.bgsm");
        let mut report = ConvertFileReport::default();
        ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
        normalize_external_bgsm_shader_data_with_overrides(
            &mut nif,
            Some(dir.path()),
            &HashMap::new(),
            &mut report,
        );

        assert!(
            value_u64(nif.blocks[0].get_field("Shader Flags 2"))
                .is_some_and(|flags| flags & SLSF2_GLOW_MAP != 0)
        );
        assert_eq!(
            value_u64(nif.blocks[0].get_field("Shader Type")),
            Some(BSLSP_SHADER_TYPE_GLOW)
        );
        assert_eq!(
            texture_at(&nif.blocks[1], 2).to_ascii_lowercase(),
            "textures\\landscape\\plants\\mineral_ultracite01_g.dds"
        );

        let dir = tempfile::tempdir().unwrap();
        for (name, emits) in [
            ("Mothman", true),
            ("Mothman01", true),
            ("Mothman02", true),
            ("MothmanWise", true),
            ("MothmanUltracite", true),
            ("MothmanGlow", true),
            ("MothmanWingGlow", true),
            ("MothmanNoEmit", false),
            ("MothmanWing", false),
        ] {
            let path = format!("materials/actors/mothman/{name}.bgsm");
            write_emittance_bgsm(dir.path(), &path, emits);
            let mut nif = external_bgsm_shader_nif(&path);
            let mut report = ConvertFileReport::default();
            ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
            normalize_external_bgsm_shader_data_with_overrides(
                &mut nif,
                Some(dir.path()),
                &HashMap::new(),
                &mut report,
            );
            assert_eq!(
                value_u64(nif.blocks[0].get_field("Shader Flags 2"))
                    .is_some_and(|flags| flags & SLSF2_GLOW_MAP != 0),
                emits,
                "{name}"
            );
            assert_eq!(
                value_u64(nif.blocks[0].get_field("Shader Type")),
                Some(if emits {
                    BSLSP_SHADER_TYPE_GLOW
                } else {
                    BSLSP_SHADER_TYPE_DEFAULT
                }),
                "{name}"
            );
            assert_eq!(
                texture_at(&nif.blocks[1], 2),
                if emits {
                    "textures\\TestGlow\\Board_g.dds"
                } else {
                    ""
                },
                "{name}"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        write_decal_bgsm(
            dir.path(),
            "materials/setdressing/nukaworldprops/signdecals01.bgsm",
        );

        let mut nif =
            external_bgsm_shader_nif("Materials\\SetDressing\\NukaWorldProps\\SignDecals01.bgsm");
        let mut report = ConvertFileReport::default();
        ensure_fo4_lighting_shader_defaults(&mut nif, &mut report, false);
        normalize_external_bgsm_shader_data_with_overrides(
            &mut nif,
            Some(dir.path()),
            &HashMap::new(),
            &mut report,
        );

        let flags1 = value_u64(nif.blocks[0].get_field("Shader Flags 1")).unwrap();
        let flags2 = value_u64(nif.blocks[0].get_field("Shader Flags 2")).unwrap();
        assert_ne!(flags1 & SLSF1_DECAL, 0);
        assert_ne!(flags1 & SLSF1_DYNAMIC_DECAL, 0);
        assert_ne!(flags2 & SLSF2_DOUBLE_SIDED as u64, 0);
    }

    fn external_bgsm_shader_nif(material_name: &str) -> NifFile {
        let mut nif = NifFile::default();
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field("Name", NifValue::String(material_name.to_string()));
        shader.set_field("Texture Set", NifValue::Ref(1));
        nif.blocks.push(shader);
        let mut texset = NifBlock::new(1, "BSShaderTextureSet");
        let mut textures = vec![NifValue::String(String::new()); FO4_TEXTURE_SLOT_COUNT];
        textures[0] = NifValue::String("textures\\TestGlow\\Board_d.dds".to_string());
        texset.set_field(
            "Num Textures",
            NifValue::UInt(FO4_TEXTURE_SLOT_COUNT as u64),
        );
        texset.set_field("Textures", NifValue::Array(textures));
        nif.blocks.push(texset);
        nif
    }

    #[test]
    fn external_material_names_and_texture_set_propagation() {
        let mut nif = NifFile::default();
        let mut source_shader = NifBlock::new(0, "BSLightingShaderProperty");
        source_shader.set_field(
            "Name",
            NifValue::String("Materials\\Interiors\\Vault\\Vault76Concrete01.BGSM".to_string()),
        );
        source_shader.set_field("Texture Set", NifValue::Ref(2));
        let mut matching_shader = NifBlock::new(1, "BSLightingShaderProperty");
        matching_shader.set_field(
            "Name",
            NifValue::String("Materials\\Interiors\\Vault\\Vault76Concrete01.BGSM".to_string()),
        );
        nif.blocks.push(source_shader);
        nif.blocks.push(matching_shader);
        nif.blocks.push(vault_texture_set_block(2));

        let mut report = ConvertFileReport::default();
        propagate_texture_sets_by_material(&mut nif, &mut report);

        assert_eq!(field_ref(&nif.blocks[1], "Texture Set"), Some(2));

        let mut nif = NifFile::default();
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field(
            "Name",
            NifValue::String("Materials\\Landscape\\Trees\\TreeForestLimbs.BGSM".to_string()),
        );
        nif.blocks.push(shader);

        let mut report = ConvertFileReport::default();
        normalize_external_material_names(&mut nif, Some("FO76"), &HashSet::new(), &mut report);

        assert_eq!(
            string_field(&nif.blocks[0], "Name").as_deref(),
            Some("Materials\\FO76\\Landscape\\Trees\\TreeForestLimbs.BGSM")
        );

        let mut nif = NifFile::default();
        let mut relocated = NifBlock::new(0, "BSLightingShaderProperty");
        relocated.set_field(
            "Name",
            NifValue::String("Materials\\SetDressing\\Crates\\WoodenCrate01Dest.BGSM".to_string()),
        );
        let mut local = NifBlock::new(1, "BSLightingShaderProperty");
        local.set_field(
            "Name",
            NifValue::String(
                "Materials\\Furniture\\WorkstationDistillery\\WorkstationDistillery01_Pipes.bgsm"
                    .to_string(),
            ),
        );
        nif.blocks.push(relocated);
        nif.blocks.push(local);

        let namespace_paths =
            HashSet::from([("materials/setdressing/crates/woodencrate01dest.bgsm".to_string())]);
        let mut report = ConvertFileReport::default();
        normalize_external_material_names(&mut nif, Some("FO76"), &namespace_paths, &mut report);

        assert_eq!(
            string_field(&nif.blocks[0], "Name").as_deref(),
            Some("Materials\\FO76\\SetDressing\\Crates\\WoodenCrate01Dest.BGSM")
        );
        assert_eq!(
            string_field(&nif.blocks[1], "Name").as_deref(),
            Some("Materials\\Furniture\\WorkstationDistillery\\WorkstationDistillery01_Pipes.bgsm")
        );

        let mut nif = NifFile::default();
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field(
            "Name",
            NifValue::String("Materials\\Landscape\\Ground\\DirtPath01.bgsm".to_string()),
        );
        nif.blocks.push(shader);

        let mut report = ConvertFileReport::default();
        normalize_external_material_names(&mut nif, Some("FO76"), &HashSet::new(), &mut report);

        assert_eq!(
            string_field(&nif.blocks[0], "Name").as_deref(),
            Some("Materials\\Landscape\\Ground\\DirtPath01.bgsm")
        );
    }

    #[test]
    fn texture_sets_namespace_and_fo76_eye_remaps() {
        let mut nif = NifFile::default();
        let mut texset = NifBlock::new(0, "BSShaderTextureSet");
        texset.set_field(
            "Textures",
            NifValue::Array(vec![
                NifValue::String("textures\\Landscape\\Trees\\TreeForestBareFrayed_d.dds".into()),
                NifValue::String("textures\\Landscape\\Trees\\TreeForestBareFrayed_n.dds".into()),
                NifValue::String(String::new()),
                NifValue::String("   ".into()),
                NifValue::String("\0\0".into()),
            ]),
        );
        nif.blocks.push(texset);

        let mut report = ConvertFileReport::default();
        normalize_texture_sets(
            &mut nif,
            "fo76",
            "fo4",
            Some("FO76"),
            &HashSet::new(),
            &mut report,
        );

        assert_eq!(
            texture_at(&nif.blocks[0], 0),
            "textures\\FO76\\Landscape\\Trees\\TreeForestBareFrayed_d.dds"
        );
        assert_eq!(
            texture_at(&nif.blocks[0], 1),
            "textures\\FO76\\Landscape\\Trees\\TreeForestBareFrayed_n.dds"
        );
        assert_eq!(texture_at(&nif.blocks[0], 2), "");
        assert_eq!(texture_at(&nif.blocks[0], 3), "");
        assert_eq!(texture_at(&nif.blocks[0], 4), "");

        let mut nif = NifFile::default();
        let mut texset = NifBlock::new(0, "BSShaderTextureSet");
        texset.set_field(
            "Textures",
            NifValue::Array(vec![
                NifValue::String("textures\\SetDressing\\Crates\\WoodenCrate01Dest_d.dds".into()),
                NifValue::String(
                    "textures\\Furniture\\WorkstationDistillery\\WorkstationDistillery01_Pipes_d.dds"
                        .into(),
                ),
            ]),
        );
        nif.blocks.push(texset);

        let namespace_paths =
            HashSet::from([("textures/setdressing/crates/woodencrate01dest_d.dds".to_string())]);
        let mut report = ConvertFileReport::default();
        normalize_texture_sets(
            &mut nif,
            "fo76",
            "fo4",
            Some("FO76"),
            &namespace_paths,
            &mut report,
        );

        assert_eq!(
            texture_at(&nif.blocks[0], 0),
            "textures\\FO76\\SetDressing\\Crates\\WoodenCrate01Dest_d.dds"
        );
        assert_eq!(
            texture_at(&nif.blocks[0], 1),
            "textures\\Furniture\\WorkstationDistillery\\WorkstationDistillery01_Pipes_d.dds"
        );

        let mut nif = NifFile::default();
        let mut texset = NifBlock::new(0, "BSShaderTextureSet");
        texset.set_field(
            "Textures",
            NifValue::Array(vec![NifValue::String(
                "Actors/Character/Eyes/EyeBrown_r.dds".into(),
            )]),
        );
        nif.blocks.push(texset);

        let mut report = ConvertFileReport::default();
        normalize_texture_sets(&mut nif, "fo76", "fo4", None, &HashSet::new(), &mut report);

        assert_eq!(
            texture_at(&nif.blocks[0], 0),
            "textures\\Actors\\Character\\Eyes\\Eye_s.dds"
        );

        let mut nif = NifFile::default();
        let mut texset = NifBlock::new(0, "BSShaderTextureSet");
        texset.set_field(
            "Textures",
            NifValue::Array(vec![NifValue::String(
                "Actors/Character/Eyes/EyeBro_r.dds".into(),
            )]),
        );
        nif.blocks.push(texset);

        let mut report = ConvertFileReport::default();
        normalize_texture_sets(&mut nif, "fo76", "fo4", None, &HashSet::new(), &mut report);

        assert_eq!(
            texture_at(&nif.blocks[0], 0),
            "textures\\Actors\\Character\\Eyes\\Eye_s.dds"
        );

        let mut nif = NifFile::default();
        let mut texset = NifBlock::new(0, "BSShaderTextureSet");
        texset.set_field(
            "Textures",
            NifValue::Array(vec![
                NifValue::String("actors/character/eyes/eyebrown_d.dds".into()),
                NifValue::String("Actors/Character/Eyes/EyeBro_n.DDS".into()),
                NifValue::String("Actors/Character/Eyes/EyeBro_r.dds".into()),
                NifValue::String("Actors/Character/Eyes/EyeBro_s.DDS".into()),
                NifValue::String("Actors/Character/Eyes/EyeBrown_l.dds".into()),
                NifValue::String("Actors/Character/Eyes/EyeBro_g.dds".into()),
            ]),
        );
        nif.blocks.push(texset);

        let mut report = ConvertFileReport::default();
        normalize_texture_sets(&mut nif, "fo76", "fo4", None, &HashSet::new(), &mut report);

        assert_eq!(
            texture_at(&nif.blocks[0], 0),
            "textures\\actors\\character\\eyes\\eyebrown_d.dds"
        );
        assert_eq!(
            texture_at(&nif.blocks[0], 1),
            "textures\\Actors\\Character\\Eyes\\EyeBrown_n.DDS"
        );
        assert_eq!(
            texture_at(&nif.blocks[0], 2),
            "textures\\Actors\\Character\\Eyes\\Eye_s.dds"
        );
        assert_eq!(
            texture_at(&nif.blocks[0], 3),
            "textures\\Actors\\Character\\Eyes\\Eye_s.DDS"
        );
        assert_eq!(
            texture_at(&nif.blocks[0], 4),
            "textures\\Actors\\Character\\Eyes\\EyeBrown_sk.dds"
        );
        assert_eq!(
            texture_at(&nif.blocks[0], 5),
            "textures\\Actors\\Character\\Eyes\\EyeBrown_sk.dds"
        );
    }

    #[test]
    fn external_bgsm_shader_data_texture_slot_sources() {
        let dir = tempfile::tempdir().unwrap();
        let material_path = dir
            .path()
            .join("materials")
            .join("landscape")
            .join("trees")
            .join("treeforestbarefrayed.bgsm");
        std::fs::create_dir_all(material_path.parent().unwrap()).unwrap();

        let mut bgsm = materials_native::bgsm::BgsmData::default();
        bgsm.header.signature = materials_native::bgsm::BGSM_SIGNATURE;
        bgsm.header.version = 20;
        bgsm.DiffuseTexture = "Landscape/Trees/TreeForestBareFrayed_d.dds".to_string();
        bgsm.NormalTexture = "Landscape/Trees/TreeForestBareFrayed_n.dds".to_string();
        bgsm.SpecularTexture = Some("Landscape/Trees/TreeForestBare_r.dds".to_string());
        bgsm.LightingTexture = Some("Landscape/Trees/TreeForestBareFrayed_l.dds".to_string());
        std::fs::write(&material_path, materials_native::bgsm::write(&bgsm)).unwrap();

        let mut nif = NifFile::default();
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field(
            "Name",
            NifValue::String("Materials\\Landscape\\Trees\\TreeForestBareFrayed.BGSM".to_string()),
        );
        nif.blocks.push(shader);

        let mut report = ConvertFileReport::default();
        normalize_external_bgsm_shader_data_with_overrides(
            &mut nif,
            Some(dir.path()),
            &HashMap::new(),
            &mut report,
        );
        normalize_external_material_names(&mut nif, Some("FO76"), &HashSet::new(), &mut report);
        normalize_texture_sets(
            &mut nif,
            "fo76",
            "fo4",
            Some("FO76"),
            &HashSet::new(),
            &mut report,
        );

        assert_eq!(
            string_field(&nif.blocks[0], "Name").as_deref(),
            Some("Materials\\FO76\\Landscape\\Trees\\TreeForestBareFrayed.BGSM")
        );
        let texset_id = field_ref(&nif.blocks[0], "Texture Set").expect("texture set ref");
        let texset = nif.get_block(texset_id as usize).expect("texture set");
        assert_eq!(
            texture_at(texset, 0),
            "textures\\FO76\\Landscape\\Trees\\TreeForestBareFrayed_d.dds"
        );
        assert_eq!(
            texture_at(texset, 1),
            "textures\\FO76\\Landscape\\Trees\\TreeForestBareFrayed_n.dds"
        );
        assert_eq!(texture_at(texset, 2), "");
        assert_eq!(
            texture_at(texset, 7),
            "textures\\FO76\\Landscape\\Trees\\TreeForestBare_s.dds"
        );

        let dir = tempfile::tempdir().unwrap();
        let material_path = dir
            .path()
            .join("materials")
            .join("landscape")
            .join("ground")
            .join("forestrocks01.bgsm");
        std::fs::create_dir_all(material_path.parent().unwrap()).unwrap();

        let mut bgsm = materials_native::bgsm::BgsmData::default();
        bgsm.header.signature = materials_native::bgsm::BGSM_SIGNATURE;
        bgsm.header.version = 20;
        bgsm.DiffuseTexture = "Landscape/Ground/ForestRocks01_d.dds".to_string();
        bgsm.NormalTexture = "Landscape/Ground/ForestRocks01_n.dds".to_string();
        bgsm.SmoothSpecTexture = "Landscape/Ground/ForestRocks01_s.dds".to_string();
        std::fs::write(&material_path, materials_native::bgsm::write(&bgsm)).unwrap();

        let mut nif = NifFile::default();
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field(
            "Name",
            NifValue::String("Materials\\Landscape\\Ground\\TEMP_GroundTexture01.bgsm".to_string()),
        );
        shader.set_field("Texture Set", NifValue::Ref(1));
        nif.blocks.push(shader);

        let mut textures = vec![NifValue::String(String::new()); FO4_TEXTURE_SLOT_COUNT];
        textures[0] = NifValue::String("Landscape/Ground/TEMP_GroundTexture01_d.dds".to_string());
        textures[1] = NifValue::String("Landscape/Ground/TEMP_GroundTexture01_n.dds".to_string());
        textures[7] = NifValue::String("Landscape/Ground/TEMP_GroundTexture01_r.dds".to_string());
        let mut texset = NifBlock::new(1, "BSShaderTextureSet");
        texset.set_field(
            "Num Textures",
            NifValue::UInt(FO4_TEXTURE_SLOT_COUNT as u64),
        );
        texset.set_field("Textures", NifValue::Array(textures));
        nif.blocks.push(texset);

        let overrides = HashMap::from([(
            "materials/landscape/ground/temp_groundtexture01.bgsm".to_string(),
            "materials/landscape/ground/forestrocks01.bgsm".to_string(),
        )]);
        let mut report = ConvertFileReport::default();
        normalize_external_bgsm_shader_data_with_overrides(
            &mut nif,
            Some(dir.path()),
            &overrides,
            &mut report,
        );

        assert_eq!(
            string_field(&nif.blocks[0], "Name").as_deref(),
            Some("Materials\\Landscape\\Ground\\TEMP_GroundTexture01.bgsm")
        );
        assert_eq!(
            texture_at(&nif.blocks[1], 0),
            "textures\\Landscape\\Ground\\ForestRocks01_d.dds"
        );
        assert_eq!(
            texture_at(&nif.blocks[1], 1),
            "textures\\Landscape\\Ground\\ForestRocks01_n.dds"
        );
        assert_eq!(
            texture_at(&nif.blocks[1], 7),
            "textures\\Landscape\\Ground\\ForestRocks01_s.dds"
        );

        let dir = tempfile::tempdir().unwrap();
        let material_path = dir
            .path()
            .join("materials")
            .join("setdressing")
            .join("playerhouse_ruin")
            .join("playerhouse_ruin_kitchenrefrigerator05.bgsm");
        let texture_path = dir
            .path()
            .join("textures")
            .join("SetDressing")
            .join("PlayerHouse_Ruin")
            .join("playerhouse_ruin_kitchenrefrigerator01_r.DDS");
        std::fs::create_dir_all(material_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(texture_path.parent().unwrap()).unwrap();
        std::fs::write(&texture_path, b"r").unwrap();

        let mut bgsm = materials_native::bgsm::BgsmData::default();
        bgsm.header.signature = materials_native::bgsm::BGSM_SIGNATURE;
        bgsm.header.version = 20;
        bgsm.DiffuseTexture =
            "SetDressing/PlayerHouse_Ruin/playerhouse_ruin_kitchenrefrigerator05_d.dds".to_string();
        bgsm.NormalTexture =
            "SetDressing/PlayerHouse_Ruin/playerhouse_ruin_kitchenrefrigerator05_n.dds".to_string();
        bgsm.SmoothSpecTexture =
            "SetDressing/PlayerHouse_Ruin/playerhouse_ruin_kitchenrefrigerator05_s.dds".to_string();
        bgsm.SpecularTexture = Some(
            "SetDressing/PlayerHouse_Ruin/playerhouse_ruin_kitchenrefrigerator01_r.DDS".to_string(),
        );
        std::fs::write(&material_path, materials_native::bgsm::write(&bgsm)).unwrap();

        let mut nif = NifFile::default();
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field(
            "Name",
            NifValue::String(
                "Materials\\SetDressing\\PlayerHouse_Ruin\\PlayerHouse_Ruin_KitchenRefrigerator05.BGSM"
                    .to_string(),
            ),
        );
        shader.set_field("Texture Set", NifValue::Ref(1));
        nif.blocks.push(shader);
        let mut texset = NifBlock::new(1, "BSShaderTextureSet");
        let mut textures = vec![NifValue::String(String::new()); FO4_TEXTURE_SLOT_COUNT];
        textures[6] = NifValue::String(
            "textures\\SetDressing\\PlayerHouse_Ruin\\playerhouse_ruin_kitchenrefrigerator05_s.dds"
                .to_string(),
        );
        texset.set_field(
            "Num Textures",
            NifValue::UInt(FO4_TEXTURE_SLOT_COUNT as u64),
        );
        texset.set_field("Textures", NifValue::Array(textures));
        nif.blocks.push(texset);

        let mut report = ConvertFileReport::default();
        normalize_external_bgsm_shader_data_with_overrides(
            &mut nif,
            Some(dir.path()),
            &HashMap::new(),
            &mut report,
        );
        normalize_external_material_names(&mut nif, Some("FO76"), &HashSet::new(), &mut report);
        normalize_texture_sets(
            &mut nif,
            "fo76",
            "fo4",
            Some("FO76"),
            &HashSet::new(),
            &mut report,
        );

        let texset_id = field_ref(&nif.blocks[0], "Texture Set").expect("texture set ref");
        let texset = nif.get_block(texset_id as usize).expect("texture set");
        assert_eq!(texture_at(texset, 6), "");
        assert_eq!(
            texture_at(texset, 7).to_ascii_lowercase(),
            "textures\\fo76\\setdressing\\playerhouse_ruin\\playerhouse_ruin_kitchenrefrigerator01_s.dds"
        );

        let mut nif = NifFile::default();
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field(
            "Name",
            NifValue::String("Materials\\Interiors\\Vault\\Vault76Concrete01.BGSM".to_string()),
        );
        shader.set_field(
            "Shader Type",
            NifValue::UInt(BSLSP_SHADER_TYPE_ENVIRONMENT_MAP),
        );
        shader.set_field("Shader Flags 1", NifValue::UInt(SLSF1_ENVIRONMENT_MAPPING));
        shader.set_field("Environment Map Scale", NifValue::Float(1.0));
        shader.set_field("Use Screen Space Reflections", NifValue::Bool(false));
        shader.set_field("Texture Set", NifValue::Ref(1));
        nif.blocks.push(shader);
        let mut texset = NifBlock::new(1, "BSShaderTextureSet");
        texset.set_field("Num Textures", NifValue::UInt(0));
        texset.set_field("Textures", NifValue::Array(Vec::new()));
        nif.blocks.push(texset);

        let mut report = ConvertFileReport::default();
        normalize_external_bgsm_shader_data_with_overrides(
            &mut nif,
            None,
            &HashMap::new(),
            &mut report,
        );

        assert_eq!(
            value_u64(nif.blocks[0].get_field("Shader Type")),
            Some(BSLSP_SHADER_TYPE_DEFAULT)
        );
        assert!(
            value_u64(nif.blocks[0].get_field("Shader Flags 1"))
                .is_some_and(|flags| flags & SLSF1_ENVIRONMENT_MAPPING == 0)
        );
        assert_eq!(
            texture_at(&nif.blocks[1], 0),
            "textures\\Interiors\\Vault\\Vault76Concrete01_d.dds"
        );
        assert_eq!(
            texture_at(&nif.blocks[1], 1),
            "textures\\Interiors\\Vault\\Vault76Concrete01_n.dds"
        );
        assert_eq!(
            texture_at(&nif.blocks[1], 7),
            "textures\\Interiors\\Vault\\Vault76Concrete01_s.dds"
        );
        assert_eq!(texture_at(&nif.blocks[1], 2), "");
        assert!(
            nif.blocks[0]
                .get_field("Use Screen Space Reflections")
                .is_none()
        );
        assert!(
            nif.blocks[0]
                .fields
                .get("Wetness Control: Use SSR")
                .is_none()
        );

        let mut nif = NifFile::default();
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field(
            "Name",
            NifValue::String(
                "Materials\\Landscape\\Rocks\\RockBoulderForest_SingleDraw01.BGSM".to_string(),
            ),
        );
        shader.set_field("Texture Clamp Mode", NifValue::UInt(3));
        nif.blocks.push(shader);

        let mut report = ConvertFileReport::default();
        normalize_external_bgsm_shader_data_with_overrides(
            &mut nif,
            None,
            &HashMap::new(),
            &mut report,
        );

        assert_eq!(
            value_u64(nif.blocks[0].get_field("Texture Clamp Mode")),
            Some(TEX_CLAMP_MODE_CLAMP_S_CLAMP_T)
        );
    }

    /// FO76 temp-ground placeholder material references survive conversion unchanged (not retargeted to FO4 DirtPath01); the
    /// mesh then uses the converted forestrocks01 material that `material_source_overrides` emits at the temp_groundtexture01
    /// output path.
    #[test]
    fn skyrim_hair_and_headgear_move_onto_fo4s_head_bone_and_bodies_stay() {
        const SKYRIM_HEAD: [f32; 3] = [0.0, -1.5475, 120.3436];
        const FO4_HEAD: [f32; 3] = [0.0, -0.8818, 120.8437];
        let add = |a: [f32; 3], b: [f32; 3]| -> [f32; 3] { std::array::from_fn(|k| a[k] + b[k]) };
        let head_bone = |nif: &mut NifFile, at: [f32; 3]| {
            let bone = nif.add_block("NiNode", None);
            nif.blocks[bone].set_field("Name", NifValue::String("HEAD".into()));
            nif.blocks[bone].set_field("Translation", NifValue::Vec3(at));
            nif.blocks[bone].set_field("Scale", NifValue::Float(1.0));
            nif.header.footer_roots = vec![bone as i32];
            bone
        };
        let temp = tempfile::tempdir().unwrap();
        let skeleton_path = temp.path().join("skeleton.nif");
        let mut skeleton = NifFile::new("fo4");
        head_bone(&mut skeleton, FO4_HEAD);
        skeleton.save(Some(skeleton_path.clone())).unwrap();
        let options = ConvertFileOptions { target_skeleton: Some(skeleton_path), ..Default::default() };

        let raw = [1.0, 6.0, 8.0];
        let placed_with = |source: &str, options: &ConvertFileOptions| {
            let mut nif = NifFile::new("fo4");
            let bone = head_bone(&mut nif, SKYRIM_HEAD);
            let skin = nif.add_block("BSSkin::Instance", None);
            nif.blocks[skin].set_field("Bones", NifValue::Array(vec![NifValue::Ref(bone as i32)]));
            let shape = nif.add_block("BSTriShape", None);
            nif.blocks[shape].set_field("Skin", NifValue::Ref(skin as i32));
            nif.blocks[shape].set_field("Vertex Data", NifValue::Array(vec![NifValue::Struct(IndexMap::from([
                ("Vertex".to_string(), NifValue::Vec3(add(raw, SKYRIM_HEAD))),
                ("Bone Weights".to_string(), NifValue::Array(vec![NifValue::Float(1.0)])),
                ("Bone Indices".to_string(), NifValue::Array(vec![NifValue::UInt(0)])),
            ]))]));
            let mut report = ConvertFileReport::default();
            rebind_translated_skin(&mut nif, Path::new(source), options, &mut report, "skyrimse");
            assert!(report.warnings.is_empty(), "{source}: {:?}", report.warnings);
            crate::operations::access::vertex_positions(&nif.blocks[shape]).unwrap()[0]
        };
        let placed = |source: &str| placed_with(source, &options);
        let close = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-3);
        for part in [r"meshes\actors\character\Character Assets\Hair\Male\Hair01.nif", "meshes/actors/character/character assets/beards/beard01.nif", "meshes/actors/character/character assets/faceparts/malebrows.nif", "meshes/actors/dlc01/character/hair/hair.nif"] {
            assert!(close(placed(part), add(raw, FO4_HEAD)), "{part}: {:?}", placed(part));
        }
        let body = "meshes/actors/character/character assets/malebody_1.nif";
        assert!(close(placed(body), add(raw, SKYRIM_HEAD)), "{:?}", placed(body));
        let helmet = "meshes/armor/iron/male/helmet.nif";
        let middle = [0.0, 1.5, 4.5];
        let larger: [f32; 3] = std::array::from_fn(|k| middle[k] + (raw[k] - middle[k]) * 1.04);
        assert!(close(placed(helmet), add(larger, FO4_HEAD)), "{:?}", placed(helmet));
        let child = ConvertFileOptions { child_model: true, ..options.clone() };
        assert!(close(placed_with(helmet, &child), add(raw, SKYRIM_HEAD)), "a child keeps FO4's head");
    }

    #[test]
    fn fo76_temp_ground_material_is_preserved_not_retargeted() {
        let tmp_guard = tempfile::tempdir().unwrap();
        let tmp = tmp_guard.path().to_path_buf();
        std::fs::create_dir_all(&tmp).unwrap();
        let src = tmp.join("src.nif");
        let dst = tmp.join("dst.nif");

        let mut nif = NifFile::new("fo76");
        let mut fields = IndexMap::new();
        fields.insert(
            "Name".to_string(),
            NifValue::String("Materials\\Landscape\\Ground\\temp_groundtexture01.bgsm".to_string()),
        );
        nif.add_block("BSLightingShaderProperty", Some(fields));
        nif.save(Some(src.clone())).unwrap();

        convert_nif_file(
            &src,
            &dst,
            "fo76",
            "fo4",
            None,
            &ConvertFileOptions::default(),
        )
        .unwrap();

        let refs = NifFile::load(&dst).unwrap().referenced_asset_paths();
        let joined = refs.materials.join(",");
        assert!(
            joined.contains("temp_groundtexture01.bgsm"),
            "temp ground material reference must be preserved, got {joined:?}"
        );
        assert!(
            !joined.contains("dirtpath01"),
            "temp ground material must NOT be retargeted to FO4 DirtPath01, got {joined:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn convert_fo76_shader_pair(options: &ConvertFileOptions) -> NifFile {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src.nif");
        let dst = tmp.path().join("dst.nif");

        let mut nif = NifFile::new("fo76");
        let mut named = IndexMap::new();
        named.insert(
            "Name".to_string(),
            NifValue::String("Materials\\Architecture\\Barn01.bgsm".to_string()),
        );
        nif.add_block("BSLightingShaderProperty", Some(named));
        let mut unnamed = IndexMap::new();
        unnamed.insert("Texture Set".to_string(), NifValue::Ref(2));
        nif.add_block("BSLightingShaderProperty", Some(unnamed));
        let mut textures = vec![NifValue::String(String::new()); 15];
        textures[0] = NifValue::String("Architecture/Barn01_d.dds".to_owned());
        textures[1] = NifValue::String("Architecture/Barn01_n.dds".to_owned());
        textures[9] = NifValue::String("Architecture/Barn01_r.dds".to_owned());
        textures[10] = NifValue::String("Architecture/Barn01_l.dds".to_owned());
        let mut texset = IndexMap::new();
        texset.insert("Num Textures".to_string(), NifValue::UInt(15));
        texset.insert("Textures".to_string(), NifValue::Array(textures));
        nif.add_block("BSShaderTextureSet", Some(texset));
        let mut effect = IndexMap::new();
        effect.insert(
            "Shader Property Data".to_string(),
            NifValue::Struct(IndexMap::from([(
                "Source Texture".to_string(),
                NifValue::String("textures\\Effects\\Glow01_l.dds".to_string()),
            )])),
        );
        nif.add_block("BSEffectShaderProperty", Some(effect));
        nif.save(Some(src.clone())).unwrap();

        convert_nif_file(&src, &dst, "fo76", "fo4", None, options).unwrap();
        NifFile::load(&dst).unwrap()
    }

    #[test]
    fn keeping_fo76_materials_keeps_the_texture_info_f4fs_reads() {
        let nif = convert_fo76_shader_pair(&ConvertFileOptions {
            keep_fo76_materials: true,
            ..ConvertFileOptions::default()
        });

        let texset = nif
            .blocks
            .iter()
            .find(|block| block.type_name == "BSShaderTextureSet")
            .unwrap();
        assert_eq!(
            value_array(texset.get_field("Textures")).len(),
            FO4_TEXTURE_SLOT_COUNT
        );
        assert_eq!(
            texture_at(texset, 0),
            "textures\\Architecture\\Barn01_d.dds"
        );
        assert_eq!(texture_at(texset, 2), "");
        assert_eq!(texture_at(texset, 7), "");
        assert_eq!(
            texture_at(texset, 8),
            "textures\\Architecture\\Barn01_l.dds"
        );
        assert_eq!(
            texture_at(texset, 9),
            "textures\\Architecture\\Barn01_r.dds"
        );

        let effect = nif
            .blocks
            .iter()
            .find(|block| block.type_name == "BSEffectShaderProperty")
            .unwrap();
        assert_eq!(
            string_field(effect, "Source Texture").as_deref(),
            Some("textures\\Effects\\Glow01_l.dds")
        );
        assert!(
            nif.referenced_asset_paths()
                .materials
                .iter()
                .any(|path| path == "materials/architecture/barn01.bgsm")
        );
    }

    fn legacy_env_pp_lighting(cubemap: &str) -> (NifFile, usize) {
        let mut nif = NifFile::new("fo4");
        let mut textures = vec![NifValue::String(String::new()); 6];
        textures[0] = NifValue::String("textures\\creatures\\alien\\alien.dds".to_string());
        textures[4] = NifValue::String(cubemap.to_string());
        let texset = nif.add_block(
            "BSShaderTextureSet",
            Some(IndexMap::from([("Textures".to_string(), NifValue::Array(textures))])),
        );
        let mut source = NifBlock::new(99, "BSShaderPPLightingProperty");
        source.set_field("Texture Set", NifValue::Ref(texset as i32));
        source.set_field(
            "Shader Flags",
            NifValue::Array(
                ["Specular", "Skinned", "Environment_Mapping", "ZBuffer_Test"]
                    .map(|f| NifValue::String(f.to_string()))
                    .to_vec(),
            ),
        );
        let shader = convert_pp_lighting(&mut nif, &source);
        (nif, shader)
    }

    #[test]
    fn legacy_env_shader_with_cubemap_becomes_fo4_environment_map_type() {
        let (mut nif, shader_id) =
            legacy_env_pp_lighting("textures\\shared\\cubemaps\\shinyglass_e.dds");
        // The legacy path alone leaves the crashing Default + env pairing.
        assert_eq!(value_u64(nif.blocks[shader_id].get_field("Shader Type")), Some(0));

        normalize_fo4_type_gated_shader_flags(&mut nif, &mut ConvertFileReport::default(), true);
        nif.rebuild_header();
        let bytes = nif.to_bytes().expect("serialize env shader");
        let reparsed = NifFile::from_bytes(&bytes, None).expect("reparse env shader");
        let shader = reparsed.get_block(shader_id).unwrap();
        assert_eq!(
            value_u64(shader.get_field("Shader Type")),
            Some(BSLSP_SHADER_TYPE_ENVIRONMENT_MAP)
        );
        let flags = value_u64(shader.get_field("Shader Flags 1")).unwrap();
        assert_ne!(flags & SLSF1_ENVIRONMENT_MAPPING, 0);
        assert_eq!(value_f64(shader.get_field("Environment Map Scale")), Some(1.0));
    }

    #[test]
    fn env_shader_without_cubemap_drops_the_env_flag_unless_kept() {
        let (mut nif, shader_id) = legacy_env_pp_lighting("");
        normalize_fo4_type_gated_shader_flags(&mut nif, &mut ConvertFileReport::default(), true);
        assert_eq!(
            value_u64(nif.blocks[shader_id].get_field("Shader Type")),
            Some(BSLSP_SHADER_TYPE_ENVIRONMENT_MAP),
            "legacy sources keep the reflection on the engine's default cubemap"
        );

        let (mut nif, shader_id) = legacy_env_pp_lighting("");
        normalize_fo4_type_gated_shader_flags(&mut nif, &mut ConvertFileReport::default(), false);
        let shader = &nif.blocks[shader_id];
        assert_eq!(value_u64(shader.get_field("Shader Type")), Some(BSLSP_SHADER_TYPE_DEFAULT));
        for field in ["Shader Flags 1", "Shader Flags 1:FO4"] {
            let flags = value_u64(shader.fields.get(field)).unwrap();
            assert_eq!(flags & SLSF1_ENVIRONMENT_MAPPING, 0, "{field}");
            assert_ne!(flags & SLSF1_SPECULAR, 0, "{field} keeps the other flags");
        }
    }

    #[test]
    fn type_gated_flags_drop_only_on_the_wrong_shader_type() {
        let mut nif = NifFile::default();
        let gated_1 = (1 << 17) | SLSF1_SKIN_TINT;
        let gated_2 = SLSF2_GLOW_MAP | (1 << 24);
        for shader_type in [0, BSLSP_SHADER_TYPE_SKIN_TINT, BSLSP_SHADER_TYPE_GLOW] {
            let mut shader = NifBlock::new(nif.blocks.len(), "BSLightingShaderProperty");
            shader.set_field("Shader Type", NifValue::UInt(shader_type));
            shader.set_field("Shader Flags 1", NifValue::UInt(gated_1 | SLSF1_SPECULAR));
            shader.set_field("Shader Flags 2", NifValue::UInt(gated_2));
            nif.blocks.push(shader);
        }
        normalize_fo4_type_gated_shader_flags(&mut nif, &mut ConvertFileReport::default(), false);
        let flags = |id: usize, field: &str| value_u64(nif.blocks[id].get_field(field)).unwrap();
        assert_eq!((flags(0, "Shader Flags 1"), flags(0, "Shader Flags 2")), (SLSF1_SPECULAR, 0));
        assert_eq!(flags(1, "Shader Flags 1"), SLSF1_SKIN_TINT | SLSF1_SPECULAR);
        assert_eq!(flags(2, "Shader Flags 2"), SLSF2_GLOW_MAP);
    }

    #[test]
    fn strip_fo76_position_data_remaps_refs_and_keeps_emitter_geometry() {
        let mut nif = NifFile::default();
        nif.blocks.push(NifBlock::new(0, "NiNode"));

        let mut shape = NifBlock::new(1, "BSTriShape");
        shape.set_field("Num Extra Data List", NifValue::UInt(3));
        shape.set_field(
            "Extra Data List",
            NifValue::Array(vec![NifValue::Ref(2), NifValue::Ref(3), NifValue::Ref(4)]),
        );
        shape.set_field("Shader Property", NifValue::Ref(5));
        shape.set_field("Vertex Desc", NifValue::UInt(0));
        shape.set_field("Num Triangles", NifValue::UInt(36));
        shape.set_field("Num Vertices", NifValue::UInt(38));
        shape.set_field("Data Size", NifValue::UInt(0));
        nif.blocks.push(shape);

        nif.blocks.push(NifBlock::new(2, "BSPositionData"));
        nif.blocks.push(NifBlock::new(3, "BSPositionData"));
        nif.blocks.push(NifBlock::new(4, "NiStringExtraData"));
        nif.blocks.push(lighting_shader_block(5, -1, 0, 0));

        let mut report = ConvertFileReport::default();
        strip_fo76_position_data(&mut nif, &mut report);

        let block_types: Vec<&str> = nif
            .blocks
            .iter()
            .map(|block| block.type_name.as_str())
            .collect();
        assert_eq!(
            block_types,
            vec![
                "NiNode",
                "BSTriShape",
                "NiStringExtraData",
                "BSLightingShaderProperty"
            ]
        );
        let shape = &nif.blocks[1];
        assert_eq!(
            shape.get_field("Num Extra Data List").map(NifValue::as_i64),
            Some(1)
        );
        assert!(matches!(
            shape.get_field("Extra Data List"),
            Some(NifValue::Array(values)) if matches!(values.as_slice(), [NifValue::Ref(2)])
        ));
        assert!(matches!(
            shape.get_field("Shader Property"),
            Some(NifValue::Ref(3))
        ));
        assert_eq!(
            shape.get_field("Num Triangles").map(NifValue::as_i64),
            Some(0)
        );
        assert_eq!(
            shape.get_field("Num Vertices").map(NifValue::as_i64),
            Some(0)
        );
        assert_eq!(
            shape.get_field("Vertex Desc").map(NifValue::as_i64),
            Some(0)
        );
        assert!(
            report
                .changes
                .iter()
                .any(|change| change.contains("Removed 2 FO76 BSPositionData"))
        );
        assert!(
            report
                .changes
                .iter()
                .any(|change| change.contains("Cleared geometry counts on 1"))
        );

        let mut nif = NifFile::default();
        nif.blocks.push(NifBlock::new(0, "NiNode"));

        let mut shape = NifBlock::new(1, "BSTriShape");
        shape.set_field("Num Extra Data List", NifValue::UInt(2));
        shape.set_field(
            "Extra Data List",
            NifValue::Array(vec![NifValue::Ref(2), NifValue::Ref(3)]),
        );
        shape.set_field("Vertex Desc", NifValue::UInt(0));
        shape.set_field("Num Triangles", NifValue::UInt(99));
        shape.set_field("Num Vertices", NifValue::UInt(177));
        shape.set_field("Data Size", NifValue::UInt(0));
        nif.blocks.push(shape);

        nif.blocks.push(NifBlock::new(2, "BSPositionData"));
        nif.blocks.push(NifBlock::new(3, "BSPositionData"));

        let mut emitter = NifBlock::new(4, "NiPSysMeshEmitter");
        emitter.set_field("Num Emitter Meshes", NifValue::UInt(1));
        emitter.set_field("Emitter Meshes", NifValue::Array(vec![NifValue::Ref(1)]));
        nif.blocks.push(emitter);

        let mut report = ConvertFileReport::default();
        strip_fo76_position_data(&mut nif, &mut report);

        let block_types: Vec<&str> = nif
            .blocks
            .iter()
            .map(|block| block.type_name.as_str())
            .collect();
        assert_eq!(
            block_types,
            vec![
                "NiNode",
                "BSTriShape",
                "BSPositionData",
                "BSPositionData",
                "NiPSysMeshEmitter"
            ]
        );
        let shape = &nif.blocks[1];
        assert_eq!(
            shape.get_field("Num Extra Data List").map(NifValue::as_i64),
            Some(2)
        );
        assert!(matches!(
            shape.get_field("Extra Data List"),
            Some(NifValue::Array(values))
                if matches!(values.as_slice(), [NifValue::Ref(2), NifValue::Ref(3)])
        ));
        assert_eq!(
            shape.get_field("Num Triangles").map(NifValue::as_i64),
            Some(99)
        );
        assert_eq!(
            shape.get_field("Num Vertices").map(NifValue::as_i64),
            Some(177)
        );
        assert!(
            report
                .changes
                .iter()
                .any(|change| change.contains("Preserved 2 FO76 BSPositionData"))
        );
    }

    #[test]
    fn skyrim_decal_placement_and_aux_bone_graphs_are_unlinked_and_removed() {
        let mut nif = NifFile::new("fo4");
        let decal = nif.add_block("BSDecalPlacementVectorExtraData", None);
        let tail = nif.add_block(
            "BSBehaviorGraphExtraData",
            Some(IndexMap::from([(
                "Behaviour Graph File".to_string(),
                NifValue::String("AuxBones\\Tail\\TailProject.hkx".to_string()),
            )])),
        );
        let bsx = nif.add_block("BSXFlags", None);
        nif.blocks[0].set_field("Num Extra Data List", NifValue::UInt(3));
        nif.blocks[0].set_field(
            "Extra Data List",
            NifValue::Array(vec![NifValue::Ref(decal as i32), NifValue::Ref(tail as i32), NifValue::Ref(bsx as i32)]),
        );
        let mut report = ConvertFileReport::default();

        drop_skyrim_extra_data_without_fo4_equivalent(&mut nif, &mut report);

        assert!(!nif.blocks.iter().any(|block| matches!(
            block.type_name.as_str(),
            "BSDecalPlacementVectorExtraData" | "BSBehaviorGraphExtraData"
        )));
        let bsx = nif.blocks.iter().position(|block| block.type_name == "BSXFlags").unwrap();
        assert_eq!(nif.blocks[0].get_field("Num Extra Data List"), Some(&NifValue::UInt(1)));
        assert_eq!(
            nif.blocks[0].get_field("Extra Data List"),
            Some(&NifValue::Array(vec![NifValue::Ref(bsx as i32)]))
        );
    }

    #[test]
    fn skyrim_body_armour_without_feet_asks_for_the_matching_naked_feet() {
        let skin = |parts: &[u64]| {
            let mut nif = NifFile::new("skyrimse");
            let rows = parts.iter().map(|part| NifValue::Struct(IndexMap::from([("Body Part".to_string(), NifValue::UInt(*part))]))).collect();
            nif.add_block("BSDismemberSkinInstance", Some(IndexMap::from([("Partitions".to_string(), NifValue::Array(rows))])));
            nif
        };
        let root = tempfile::tempdir().unwrap();
        let mut report = ConvertFileReport::default();
        // Boots/feet partition present, no body partition, a first-person mesh, or a creature/hair
        // mesh outside the armour and clothes folders: nothing to add.
        add_skyrim_naked_feet(&mut skin(&[32, 37]), Path::new("meshes/armor/torsom_1.nif"), root.path(), false, false, &mut report);
        add_skyrim_naked_feet(&mut skin(&[34]), Path::new("meshes/armor/gauntletsm_1.nif"), root.path(), false, false, &mut report);
        add_skyrim_naked_feet(&mut skin(&[32]), Path::new("meshes/armor/1stpersontorsom_1.nif"), root.path(), false, false, &mut report);
        add_skyrim_naked_feet(&mut skin(&[32]), Path::new("x/armor/meshes/actors/dragon/dragontundra.nif"), root.path(), false, false, &mut report);
        add_skyrim_naked_feet(&mut skin(&[32]), Path::new("meshes/actors/character/character assets/hair/khajiitmalehair01.nif"), root.path(), false, false, &mut report);
        assert!(report.warnings.is_empty() && report.changes.is_empty());
        add_skyrim_naked_feet(&mut skin(&[32, 38]), Path::new(r"X:\skyrimse\Meshes\DLC02\Clothes\torsof_0.nif"), root.path(), false, false, &mut report);
        assert!(report.warnings[0].contains("femalefeet_0.nif"), "{:?}", report.warnings);
        add_skyrim_naked_feet(&mut skin(&[32]), Path::new("meshes/armor/iron/f/cuirassheavy_1.nif"), root.path(), true, false, &mut report);
        assert!(report.warnings[1].contains("femalefeet_1.nif"), "{:?}", report.warnings);
    }

    #[test]
    fn legacy_meat_caps_and_pipboy_on_are_unlinked_body_stays() {
        let mut nif = NifFile::new("fnv");
        let partitions = |parts: &[u64]| {
            let rows = parts
                .iter()
                .map(|part| NifValue::Struct(IndexMap::from([("Body Part".to_string(), NifValue::UInt(*part))])))
                .collect();
            IndexMap::from([("Partitions".to_string(), NifValue::Array(rows))])
        };
        let mut shape = |name: &str, parts: &[u64]| {
            let skin = nif.add_block("BSDismemberSkinInstance", Some(partitions(parts)));
            nif.add_block(
                "NiTriShape",
                Some(IndexMap::from([
                    ("Name".to_string(), NifValue::String(name.to_string())),
                    ("Skin Instance".to_string(), NifValue::Ref(skin as i32)),
                ])),
            )
        };
        let cap = shape("MeatCapNeckBody", &[201]);
        let limb_caps = shape("limbcaps", &[103, 105, 107, 110]);
        let pipboy_on = shape("pipboyon", &[3]);
        let suffixed_pipboy_on = shape("PipBoyOn1:0", &[3]);
        let pipboy_off = shape("pipboyoff:0", &[3]);
        let body = shape("UpperBody", &[10, 3000, 5000, 0]);
        let children = [cap, limb_caps, pipboy_on, suffixed_pipboy_on, pipboy_off, body].map(|id| NifValue::Ref(id as i32)).to_vec();
        nif.blocks[0].set_field("Num Children", NifValue::UInt(6));
        nif.blocks[0].set_field("Children", NifValue::Array(children));
        let mut report = ConvertFileReport::default();

        drop_legacy_engine_toggled_shapes(&mut nif, &mut report);

        assert_eq!(nif.blocks[0].get_field("Children"), Some(&NifValue::Array(vec![NifValue::Ref(pipboy_off as i32), NifValue::Ref(body as i32)])));
        assert_eq!(nif.blocks[0].get_field("Num Children"), Some(&NifValue::UInt(2)));

        // The converted body keeps a stale legacy `Data` index; the prune must not follow it.
        nif.blocks[body].type_name = "BSSubIndexTriShape".to_string();
        nif.blocks[body].set_field("Data", NifValue::Ref(pipboy_on as i32));
        assert!(!crate::skin::first_person::reachable_from_root(&nif).contains(&pipboy_on));
        prune_unreachable_legacy_blocks(&mut nif, &mut report);
        let names: Vec<_> = nif.blocks.iter().filter_map(|block| match block.get_field("Name") {
            Some(NifValue::String(name)) if !name.is_empty() => Some(name.as_str()),
            _ => None,
        }).collect();
        assert_eq!(names, ["pipboyoff:0", "UpperBody"]);
    }

    #[test]
    fn shaderless_legacy_shapes_are_removed_drawn_skinned_and_emitter_shapes_stay() {
        // A NiTriStrips with only a NiMaterialProperty crashes BSMeshCombiner on its null shader property when merged into a SCOL.
        // A skinned shape with a BSShaderNoLightingProperty stays: creature segmentation counts every source skin.
        let mut nif = NifFile::new("fo4");
        let shader = nif.add_block("BSLightingShaderProperty", None);
        let mut shape = |name: &str, shader: i32| {
            nif.add_block(
                "BSTriShape",
                Some(IndexMap::from([
                    ("Name".to_string(), NifValue::String(name.to_string())),
                    ("Shader Property".to_string(), NifValue::Ref(shader)),
                ])),
            )
        };
        let drawn = shape("OffRmFloorHolePlatform02:2:0", shader as i32);
        let shaderless = shape("HtlRmFloorHolePlatform02:0", -1);
        let emitter = shape("EmitterMesh", -1);
        let skin = nif.add_block("BSSkin::Instance", None);
        let skinned = nif.add_block(
            "BSSubIndexTriShape",
            Some(IndexMap::from([
                ("Name".to_string(), NifValue::String("karnak:0".to_string())),
                ("Shader Property".to_string(), NifValue::Ref(-1)),
                ("Skin".to_string(), NifValue::Ref(skin as i32)),
            ])),
        );
        nif.add_block(
            "NiPSysMeshEmitter",
            Some(IndexMap::from([("Emitter Meshes".to_string(), NifValue::Array(vec![NifValue::Ref(emitter as i32)]))])),
        );
        let children = [drawn, shaderless, emitter, skinned].map(|id| NifValue::Ref(id as i32)).to_vec();
        nif.blocks[0].set_field("Num Children", NifValue::UInt(4));
        nif.blocks[0].set_field("Children", NifValue::Array(children));
        let mut report = ConvertFileReport::default();

        drop_shaderless_legacy_shapes(&mut nif, &mut report);

        let shape_names: Vec<_> = nif
            .blocks
            .iter()
            .filter(|block| is_bs_geometry_shape(block))
            .filter_map(|block| match block.get_field("Name") {
                Some(NifValue::String(name)) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(shape_names, ["OffRmFloorHolePlatform02:2:0", "EmitterMesh", "karnak:0"]);
        assert_eq!(nif.blocks[0].get_field("Num Children"), Some(&NifValue::UInt(3)));
        let children = ref_array(nif.blocks[0].get_field("Children"));
        assert!(children.iter().all(|id| *id >= 0 && is_bs_geometry_shape(&nif.blocks[*id as usize])));
    }

    #[test]
    fn removing_a_shaderless_shape_removes_its_palette_entry_target_and_sequence_block() {
        let mut nif = NifFile::new("fo4");
        let shader = nif.add_block("BSLightingShaderProperty", None);
        let shape = |nif: &mut NifFile, name: &str, shader: i32| {
            nif.add_block(
                "BSTriShape",
                Some(IndexMap::from([
                    ("Name".to_string(), NifValue::String(name.to_string())),
                    ("Shader Property".to_string(), NifValue::Ref(shader)),
                ])),
            )
        };
        let kept = shape(&mut nif, "Kept:0", shader as i32);
        let doomed = shape(&mut nif, "Trigger:0", -1);
        let entry = |name: &str, id: usize| {
            NifValue::Struct(IndexMap::from([
                ("Name".to_string(), NifValue::String(name.to_string())),
                ("AV Object".to_string(), NifValue::Ref(id as i32)),
            ]))
        };
        nif.add_block(
            "NiDefaultAVObjectPalette",
            Some(IndexMap::from([
                ("Num Objs".to_string(), NifValue::UInt(2)),
                ("Objs".to_string(), NifValue::Array(vec![entry("Kept:0", kept), entry("Trigger:0", doomed)])),
            ])),
        );
        nif.add_block(
            "NiMultiTargetTransformController",
            Some(IndexMap::from([
                ("Num Extra Targets".to_string(), NifValue::UInt(2)),
                ("Extra Targets".to_string(), NifValue::Array(vec![NifValue::Ref(kept as i32), NifValue::Ref(doomed as i32)])),
            ])),
        );
        let link = |name: &str| NifValue::Struct(IndexMap::from([("Node Name".to_string(), NifValue::String(name.to_string()))]));
        nif.add_block(
            "NiControllerSequence",
            Some(IndexMap::from([
                ("Num Controlled Blocks".to_string(), NifValue::UInt(2)),
                ("Controlled Blocks".to_string(), NifValue::Array(vec![link("Kept:0"), link("Trigger:0")])),
            ])),
        );
        nif.blocks[0].set_field("Children", NifValue::Array([kept, doomed].map(|id| NifValue::Ref(id as i32)).to_vec()));
        nif.blocks[0].set_field("Num Children", NifValue::UInt(2));

        assert_eq!(drop_shaderless_shapes(&mut nif), 1);

        let at = |type_name: &str| nif.blocks.iter().find(|block| block.type_name == type_name).unwrap();
        assert_eq!(at("NiDefaultAVObjectPalette").get_field("Num Objs"), Some(&NifValue::UInt(1)));
        assert_eq!(value_array(at("NiDefaultAVObjectPalette").get_field("Objs")).len(), 1);
        assert_eq!(ref_array(at("NiMultiTargetTransformController").get_field("Extra Targets")).len(), 1);
        assert_eq!(value_array(at("NiControllerSequence").get_field("Controlled Blocks")).len(), 1);
    }

    #[test]
    fn prune_fo76_temp_ground_decal_shapes_removes_only_decal_overlay() {
        let mut nif = NifFile::new("fo76");
        let base_shader = nif.add_block(
            "BSLightingShaderProperty",
            Some(IndexMap::from([(
                "Name".to_string(),
                NifValue::String(
                    "C:\\Projects\\76\\Build\\PC\\Data\\Materials\\Landscape\\Ground\\TEMP_GroundTexture01.bgsm"
                        .to_string(),
                ),
            )])),
        );
        let decal_shader = nif.add_block(
            "BSLightingShaderProperty",
            Some(IndexMap::from([(
                "Name".to_string(),
                NifValue::String(
                    "Materials\\Landscape\\Ground\\TEMP_GroundTexture01Decal.BGSM".to_string(),
                ),
            )])),
        );
        let alpha = nif.add_block("NiAlphaProperty", None);
        let base_shape = nif.add_block(
            "BSTriShape",
            Some(IndexMap::from([
                (
                    "Name".to_string(),
                    NifValue::String("ECliffCurved02:0".to_string()),
                ),
                (
                    "Shader Property".to_string(),
                    NifValue::Ref(base_shader as i32),
                ),
                ("Alpha Property".to_string(), NifValue::Ref(-1)),
            ])),
        );
        let decal_shape = nif.add_block(
            "BSTriShape",
            Some(IndexMap::from([
                (
                    "Name".to_string(),
                    NifValue::String("ECliffCurved02:1".to_string()),
                ),
                (
                    "Shader Property".to_string(),
                    NifValue::Ref(decal_shader as i32),
                ),
                ("Alpha Property".to_string(), NifValue::Ref(alpha as i32)),
            ])),
        );
        nif.blocks[0].set_field("Num Children", NifValue::UInt(2));
        nif.blocks[0].set_field(
            "Children",
            NifValue::Array(vec![
                NifValue::Ref(base_shape as i32),
                NifValue::Ref(decal_shape as i32),
            ]),
        );
        let mut report = ConvertFileReport::default();

        prune_fo76_temp_ground_decal_shapes(&mut nif, &mut report);

        assert!(nif.blocks.iter().any(|block| {
            block.type_name == "BSTriShape"
                && matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == "ECliffCurved02:0")
        }));
        assert!(!nif.blocks.iter().any(|block| {
            block.type_name == "BSTriShape"
                && matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == "ECliffCurved02:1")
        }));
        assert!(!nif.blocks.iter().any(|block| {
            matches!(
                block.get_field("Name"),
                Some(NifValue::String(name))
                    if name.to_ascii_lowercase().contains("temp_groundtexture01decal")
            )
        }));
        assert!(
            nif.blocks
                .iter()
                .all(|block| block.type_name != "NiAlphaProperty")
        );
        assert!(matches!(
            nif.blocks[0].get_field("Children"),
            Some(NifValue::Array(children)) if children.len() == 1
        ));
        assert!(
            report
                .changes
                .iter()
                .any(|change| change.contains("ECliffCurved02:1"))
        );
    }

    /// A worn shield moves its body onto the turned child node, and FO4 drives a model from a child body through
    /// `bhkNPCollisionProxyObject::UpdateWorldData`, which crashes. The body stays dynamic on the root, turned with the shield.
    #[test]
    #[ignore = "requires extracted Skyrim SE game assets"]
    fn real_skyrim_shield_keeps_a_turned_dynamic_body_on_its_root() {
        let meshes = std::env::var("MODKIT_SKYRIM_MESH_ROOT").map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extracted/skyrimse/meshes"));
        // The rest hang their body on a child node in Skyrim.
        for relative in [
            "armor/iron/shield.nif",
            "dlc02/armor/chitinshield/chitinshield.nif",
            "weapons/dwarven/dwarvenspherebowdummyobject.nif",
            "weapons/ebony/ebonyshield.nif",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let output = temp.path().join("out.nif");
            let report = convert_nif_file(&meshes.join(relative), &output, "skyrimse", "fo4", None, &ConvertFileOptions::default()).unwrap();
            assert!(report.errors.is_empty(), "{relative}: {:?}", report.errors);
            assert_eq!(report.rigid_shield, relative.contains("shield"), "{relative}: only shields hang as shields");
            let nif = NifFile::load(output).unwrap();
            if report.rigid_shield {
                let prn = nif.blocks.iter().find(|block| block.get_field("Name") == Some(&NifValue::String("Prn".into()))).unwrap();
                assert_eq!(prn.get_field("String Data"), Some(&NifValue::String("LArm_Hand".into())), "{relative}: off the WeaponLeft FO4's walk swings");
            }
            let root = nif.header.footer_roots[0];
            let collision = field_ref(&nif.blocks[root as usize], "Collision Object").filter(|id| *id >= 0).expect("the root holds the collision") as usize;
            assert_eq!(field_ref(&nif.blocks[collision], "Target"), Some(root), "{relative}");
            assert_eq!(nif.find_blocks("bhkNPCollisionObject").len(), 1, "{relative}: no other collision under the basis");
            let blob = collision_physics_blob(&nif, &nif.blocks[collision]).unwrap();
            let summary: serde_json::Value = serde_json::from_str(&havok_native::api::havok_collision_summary(&blob).unwrap()).unwrap();
            let body = &summary["bodies"][0];
            assert_eq!((&body["layer"], &body["motion_id"], &body["flags"]), (&serde_json::json!(5), &serde_json::json!(0), &serde_json::json!(128)), "{relative}: {body}");
            let shape = havok_native::collision::preview::extract_preview_meshes_from_blob(&blob, HAVOK_SCALE, None).unwrap();
            let bounds = shape.iter().flat_map(|mesh| &mesh.vertices).map(|v| v.map(f64::from)).fold(None, grow_aabb).unwrap();
            let visible = visible_world_aabb(&nif).unwrap();
            println!("{relative}: collision {bounds:?} mesh {visible:?}");
            for axis in 0..3 {
                for side in 0..2 {
                    assert!((bounds[side][axis] - visible[side][axis]).abs() < 4.0, "{relative}: collision {bounds:?} vs turned mesh {visible:?}");
                }
            }
        }
    }
}
