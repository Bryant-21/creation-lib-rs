use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use rayon::prelude::*;
use serde::Deserialize;
use serde_json::Value as JsonValue;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MaterialEntry {
    pub source_path: String,
    #[serde(default)]
    pub resolved_path: String,
    #[serde(default)]
    pub is_cdb_ref: bool,
    #[serde(default)]
    pub output_subpath: Option<String>,
    #[serde(default)]
    pub texture_namespace: Option<String>,
    #[serde(default)]
    pub texture_namespace_paths: HashSet<String>,
}

pub struct ConvertMaterialsRequest {
    pub materials: Vec<MaterialEntry>,
    pub source_game: Option<Game>,
    pub target_game: Option<Game>,
    pub asset_prefix: String,
    pub source_materialsdb: Option<PathBuf>,
    pub overwrite_existing: bool,
    pub bgsm_default_overrides: Vec<(String, JsonValue)>,
    pub convert_all: bool,
    pub pbr_carry: bool,
    /// Normalized material key (lowercase, `/`-separated, `materials/`-prefixed) to a data-relative replacement
    /// source path. Applies to every converted entry, including `convert_all` ones.
    pub source_path_overrides: HashMap<String, String>,
    pub target_asset_paths: HashSet<String>,
    /// Prefixes whose materials overwrite a same-path target-game asset instead of being skipped as base-owned.
    pub base_overwrite_prefixes: Vec<String>,
    /// Keys in `normalize_target_asset_key` form.
    pub base_overwrite_paths: HashSet<String>,
    /// Write each BGSM/BGEM byte for byte to its usual output path, for renderers that read the source game's materials natively.
    pub copy_as_authored: bool,
    /// With `copy_as_authored`: copied BGSMs rooted on a relocated root point at its namespaced copy.
    pub root_material_relocation: Option<RootMaterialRelocation>,
}

/// Root materials (templates) shipped under `namespace` instead of their own path, where they would replace
/// the target game's same-named templates.
#[derive(Clone, Debug, Default)]
pub struct RootMaterialRelocation {
    pub namespace: String,
    /// Lower-case, `/`-separated, relative to `Materials` (`template/basicrough.bgsm`).
    pub relocated: HashSet<String>,
}

fn normalize_target_asset_key(value: &str) -> String {
    let normalized = value.replace('\\', "/");
    let trimmed = normalized.trim().trim_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    lower.strip_prefix("data/").unwrap_or(&lower).to_string()
}

/// Normalizes an overwrite prefix to a directory-scoped key. The trailing slash keeps
/// `materials/weapons/handmade/` from also matching `materials/weapons/handmade_hotrod/`.
pub fn normalize_base_overwrite_prefix(value: &str) -> String {
    let key = normalize_target_asset_key(value);
    if key.is_empty() {
        key
    } else {
        format!("{key}/")
    }
}

pub fn path_is_base_overwrite_allowed(subpath: &str, prefixes: &[String]) -> bool {
    if prefixes.is_empty() {
        return false;
    }
    let key = normalize_target_asset_key(subpath);
    prefixes
        .iter()
        .any(|prefix| !prefix.is_empty() && key.starts_with(prefix.as_str()))
}

impl ConvertMaterialsRequest {
    pub fn from_json(v: &JsonValue) -> Result<Self, String> {
        let materials: Vec<MaterialEntry> = serde_json::from_value(
            v.get("materials")
                .cloned()
                .unwrap_or(JsonValue::Array(vec![])),
        )
        .map_err(|e| format!("materials: {e}"))?;

        let source_game = v
            .get("source_game")
            .and_then(|g| g.as_str())
            .and_then(Game::from_str);
        let target_game = v
            .get("target_game")
            .and_then(|g| g.as_str())
            .and_then(Game::from_str);
        let asset_prefix = v
            .get("asset_prefix")
            .and_then(|p| p.as_str())
            .unwrap_or("")
            .to_owned();
        let source_materialsdb = v
            .get("source_materialsdb")
            .and_then(|p| p.as_str())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let overwrite_existing = v
            .get("overwrite_existing")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let bgsm_default_overrides: Vec<(String, JsonValue)> = v
            .get("bgsm_default_overrides")
            .and_then(|o| o.as_object())
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        let convert_all = v
            .get("convert_all")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let pbr_carry = v
            .get("pbr_carry")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);

        Ok(ConvertMaterialsRequest {
            materials,
            source_game,
            target_game,
            asset_prefix,
            source_materialsdb,
            overwrite_existing,
            bgsm_default_overrides,
            convert_all,
            pbr_carry,
            source_path_overrides: HashMap::new(),
            target_asset_paths: v
                .get("target_asset_paths")
                .and_then(JsonValue::as_array)
                .into_iter()
                .flatten()
                .filter_map(JsonValue::as_str)
                .map(normalize_target_asset_key)
                .collect(),
            base_overwrite_prefixes: v
                .get("base_overwrite_prefixes")
                .and_then(JsonValue::as_array)
                .into_iter()
                .flatten()
                .filter_map(JsonValue::as_str)
                .map(normalize_base_overwrite_prefix)
                .filter(|prefix| !prefix.is_empty())
                .collect(),
            base_overwrite_paths: HashSet::new(),
            copy_as_authored: false,
            root_material_relocation: None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Game {
    Fo3,
    Fnv,
    Fo4,
    Fo76,
    Skyrim,
    SkyrimSe,
    Starfield,
    Oblivion,
}

impl Game {
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "fo3" => Some(Self::Fo3),
            "fnv" => Some(Self::Fnv),
            "fo4" => Some(Self::Fo4),
            "fo76" => Some(Self::Fo76),
            "skyrim" => Some(Self::Skyrim),
            "skyrimse" => Some(Self::SkyrimSe),
            "starfield" => Some(Self::Starfield),
            "oblivion" => Some(Self::Oblivion),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum MaterialModel {
    SpecGloss,     // FO4, SkyrimSE, FO3, FNV, Oblivion, Skyrim
    MetallicRough, // FO76, Starfield
}

fn material_model(game: Game) -> MaterialModel {
    match game {
        Game::Fo76 | Game::Starfield => MaterialModel::MetallicRough,
        _ => MaterialModel::SpecGloss,
    }
}

fn rename_texture_basename_fo76_to_fo4(basename: &str) -> Option<String> {
    let (stem, ext) = if let Some(dot) = basename.rfind('.') {
        (&basename[..dot], &basename[dot..])
    } else {
        (basename, "")
    };
    let stem_lower = stem.to_lowercase();
    if stem_lower.ends_with("_r") {
        return Some(format!("{}_s{}", &stem[..stem.len() - 2], ext));
    }
    if stem_lower.ends_with("_l") {
        return Some(format!("{}_g{}", &stem[..stem.len() - 2], ext));
    }
    None
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> Option<String> {
    let lower = haystack.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    match lower.find(&needle_lower) {
        Some(idx) => Some(format!(
            "{}{}{}",
            &haystack[..idx],
            replacement,
            &haystack[idx + needle.len()..]
        )),
        None => None,
    }
}

fn repair_stock_character_head_texture_dir(norm: &str) -> String {
    const REPAIRS: &[(&str, &str)] = &[
        (
            "actors/character/basehumanfemale/midagefemalehead_",
            "Actors/Character/MidAgedFemale/MidAgeFemaleHead_",
        ),
        (
            "actors/character/basehumanfemale/oldhumanfemalehead_",
            "Actors/Character/OldHumanFemale/OldHumanFemaleHead_",
        ),
        (
            "actors/character/basehumanmale/oldhumanmalehead_",
            "Actors/Character/OldHumanMale/OldHumanMaleHead_",
        ),
        (
            "actors/character/basehumanmale/mayor_",
            "Actors/Character/Mayor/Mayor_",
        ),
    ];
    let mut repaired = norm.to_owned();
    for (dangling, replacement) in REPAIRS {
        if let Some(next) = replace_case_insensitive(&repaired, dangling, replacement) {
            repaired = next;
        }
    }
    repaired
}

fn repair_dangling_fo76_texture_dir(norm: &str) -> String {
    if let Some(repaired) = replace_case_insensitive(
        norm,
        "actors/customization/character/corpse/",
        "Actors/Corpse/",
    ) {
        return repaired;
    }
    let repaired =
        replace_case_insensitive(norm, "actors/customization/character/", "Actors/Character/")
            .unwrap_or_else(|| norm.to_owned());
    repair_stock_character_head_texture_dir(&repaired)
}

fn rewrite_texture_path_fo76_to_fo4(path: &str) -> String {
    let clean = path.trim_end_matches('\0');
    if clean.is_empty() {
        return path.to_owned();
    }
    let norm = repair_dangling_fo76_texture_dir(&clean.replace('\\', "/"));
    let (dir_part, basename) = if let Some(idx) = norm.rfind('/') {
        (&norm[..=idx], &norm[idx + 1..])
    } else {
        ("", norm.as_str())
    };
    if let Some(new_base) = rename_texture_basename_fo76_to_fo4(basename) {
        return format!("{}{}", dir_part, new_base);
    }
    norm
}

fn material_texture_slot_path(path: &str) -> String {
    let clean = path.trim_end_matches('\0').trim();
    if clean.is_empty() {
        return String::new();
    }
    let mut rel = clean.replace('\\', "/");
    let lower = rel.to_lowercase();
    if lower.starts_with("data/textures/") {
        rel = rel[14..].to_owned();
    } else if lower.starts_with("textures/") || lower.starts_with("data/") {
        rel = rel
            .split_once('/')
            .map(|(_, rest)| rest)
            .unwrap_or("")
            .to_owned();
    }
    strip_known_asset_prefix(&rel)
        .trim_start_matches(|c| c == '/' || c == '\\')
        .replace('\\', "/")
}

fn strip_known_asset_prefix(path: &str) -> &str {
    let mut parts = path.splitn(2, '/');
    let first = parts.next().unwrap_or_default();
    if mk_core::asset_path::is_known_asset_prefix(first) {
        parts.next().unwrap_or_default()
    } else {
        path
    }
}

fn expected_material_signature(source_path: &str) -> Option<u32> {
    let lower = source_path.to_ascii_lowercase();
    if lower.ends_with(".bgsm") {
        Some(crate::bgsm::BGSM_SIGNATURE)
    } else if lower.ends_with(".bgem") {
        Some(crate::bgem::BGEM_SIGNATURE)
    } else {
        None
    }
}

fn existing_output_matches_signature(
    path: &Path,
    source_path: &str,
    source_game: Game,
    target_game: Game,
) -> bool {
    let Some(expected) = expected_material_signature(source_path) else {
        return true;
    };
    let Ok(bytes) = source_vfs::read(path) else {
        return false;
    };
    if bytes.len() < 4 {
        return false;
    }
    if u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) != expected {
        return false;
    }
    // An FO76 byte copy left by a native-assets run: FO4's reader misreads it past
    // the buffer, so a conversion run must replace it.
    if matches!(source_game, Game::Fo76 | Game::Starfield)
        && material_model(target_game) == MaterialModel::SpecGloss
        && bytes.len() >= 8
        && u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]])
            > BGSM_VERSION_FO4.max(BGEM_VERSION_FO4)
    {
        return false;
    }
    if expected == crate::bgsm::BGSM_SIGNATURE
        && source_game == Game::Fo76
        && material_model(target_game) == MaterialModel::SpecGloss
    {
        let Ok(bgsm) = crate::bgsm::parse(&bytes) else {
            return false;
        };
        if source_path_preserves_fo76_emittance(source_path)
            || source_path_has_named_glow_material(source_path)
        {
            return bgsm.EmitEnabled
                && bgsm.Glowmap
                && bgsm.EmittanceColor.is_some()
                && bgsm
                    .GlowTexture
                    .as_deref()
                    .is_some_and(|texture| !texture.trim_end_matches('\0').trim().is_empty());
        }
        if suppress_fo76_bgsm_emittance(source_path, BGSM_VERSION_FO4 + 1) {
            return !bgsm.EmitEnabled;
        }
    }
    true
}

fn remove_invalid_output(path: &Path) {
    if source_vfs::is_file(&path) {
        let _ = fs::remove_file(path);
    }
}

fn json_bool(v: &JsonValue, key: &str, default: bool) -> bool {
    v.get(key).and_then(JsonValue::as_bool).unwrap_or(default)
}

fn json_bool_any(v: &JsonValue, keys: &[&str], default: bool) -> bool {
    keys.iter()
        .find_map(|key| v.get(*key).and_then(JsonValue::as_bool))
        .unwrap_or(default)
}

fn json_f32(v: &JsonValue, key: &str, default: f32) -> f32 {
    v.get(key)
        .and_then(JsonValue::as_f64)
        .map(|value| value as f32)
        .unwrap_or(default)
}

fn json_u8_from_f32(v: &JsonValue, key: &str, default: u8) -> u8 {
    json_f32(v, key, default as f32).clamp(0.0, 255.0).round() as u8
}

fn json_u8(v: &JsonValue, key: &str, default: u8) -> u8 {
    v.get(key)
        .and_then(JsonValue::as_u64)
        .map(|value| value.min(u8::MAX as u64) as u8)
        .unwrap_or(default)
}

fn json_string(v: &JsonValue, key: &str) -> String {
    v.get(key)
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_owned()
}

fn json_string_any(v: &JsonValue, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| v.get(*key).and_then(JsonValue::as_str))
        .unwrap_or("")
        .to_owned()
}

fn json_optional_string(v: &JsonValue, key: &str) -> Option<String> {
    Some(json_string(v, key))
}

fn json_color3(v: &JsonValue, key: &str, default: [f32; 3]) -> [f32; 3] {
    let Some(value) = v.get(key) else {
        return default;
    };
    if let Some(items) = value.as_array() {
        if items.len() >= 3 {
            return [
                items[0].as_f64().unwrap_or(default[0] as f64) as f32,
                items[1].as_f64().unwrap_or(default[1] as f64) as f32,
                items[2].as_f64().unwrap_or(default[2] as f64) as f32,
            ];
        }
    }
    let Some(text) = value.as_str() else {
        return default;
    };
    let hex = text.trim().trim_start_matches('#');
    if hex.len() < 6 {
        return default;
    }
    let parse = |range: std::ops::Range<usize>| {
        u8::from_str_radix(&hex[range], 16)
            .map(|component| component as f32 / 255.0)
            .ok()
    };
    match (parse(0..2), parse(2..4), parse(4..6)) {
        (Some(r), Some(g), Some(b)) => [r, g, b],
        _ => default,
    }
}

fn json_alpha_blend_modes(v: &JsonValue) -> (u8, u32, u32) {
    match json_string(v, "eAlphaBlendMode")
        .to_ascii_lowercase()
        .as_str()
    {
        "standard" => (1, 6, 7),
        "additive" => (2, 6, 7),
        "multiplicative" | "multiply" => (3, 6, 7),
        _ => (0, 6, 7),
    }
}

fn json_material_header(v: &JsonValue, signature: u32, version: u32) -> crate::base::BaseHeader {
    let (alpha_blend_mode0, alpha_blend_mode1, alpha_blend_mode2) = json_alpha_blend_modes(v);
    crate::base::BaseHeader {
        signature,
        version,
        tile_u: json_bool(v, "bTileU", false),
        tile_v: json_bool(v, "bTileV", false),
        u_offset: json_f32(v, "fUOffset", 0.0),
        v_offset: json_f32(v, "fVOffset", 0.0),
        u_scale: json_f32(v, "fUScale", 1.0),
        v_scale: json_f32(v, "fVScale", 1.0),
        alpha: json_f32(v, "fAlpha", 1.0),
        alpha_blend_mode0,
        alpha_blend_mode1,
        alpha_blend_mode2,
        alpha_test_ref: json_u8_from_f32(v, "fAlphaTestRef", 128),
        alpha_test: json_bool(v, "bAlphaTest", false),
        zbuffer_write: json_bool(v, "bZBufferWrite", true),
        zbuffer_test: json_bool(v, "bZBufferTest", true),
        ssr: json_bool(v, "bScreenSpaceReflections", false),
        wet_ssr: false,
        decal: json_bool(v, "bDecal", false),
        two_sided: json_bool(v, "bTwoSided", false),
        decal_nofade: json_bool(v, "bDecalNoFade", false),
        non_occluder: json_bool(v, "bNonOccluder", false),
        refraction: json_bool(v, "bRefraction", false),
        refraction_falloff: json_bool(v, "bRefractionFalloff", false),
        refraction_power: json_f32(v, "fRefractionPower", 0.0),
        env_mapping: None,
        env_mapping_mask_scale: None,
        depth_bias: Some(json_bool(v, "bDepthBias", false)),
        grayscale_to_palette_color: json_bool(v, "bGrayscaleToPaletteColor", false),
        mask_writes: Some(0),
    }
}

fn parse_json_bgsm(data: &[u8]) -> Result<crate::bgsm::BgsmData, String> {
    let v: JsonValue = serde_json::from_slice(data).map_err(|e| e.to_string())?;
    if !v.is_object() {
        return Err("expected JSON object".to_owned());
    }
    Ok(crate::bgsm::BgsmData {
        header: json_material_header(&v, crate::bgsm::BGSM_SIGNATURE, 20),
        DiffuseTexture: json_string(&v, "sDiffuseTexture"),
        NormalTexture: json_string(&v, "sNormalTexture"),
        SmoothSpecTexture: json_string(&v, "sSmoothSpecTexture"),
        GreyscaleTexture: json_string(&v, "sGreyscaleTexture"),
        EnvmapTexture: None,
        GlowTexture: json_optional_string(&v, "sGlowTexture"),
        InnerLayerTexture: None,
        WrinklesTexture: json_optional_string(&v, "sWrinklesTexture"),
        DisplacementTexture: None,
        SpecularTexture: json_optional_string(&v, "sSpecularTexture"),
        LightingTexture: json_optional_string(&v, "sLightingTexture"),
        FlowTexture: json_optional_string(&v, "sFlowTexture"),
        DistanceFieldAlphaTexture: json_optional_string(&v, "sDistanceFieldAlphaTexture"),
        EnableEditorAlphaRef: json_bool(&v, "bEnableEditorAlphaRef", false),
        RimLighting: None,
        RimPower: None,
        BackLightPower: None,
        SubsurfaceLighting: None,
        SubsurfaceLightingRolloff: None,
        Translucency: Some(json_bool(&v, "bTranslucency", false)),
        TranslucencyThickObject: Some(json_bool(&v, "bTranslucencyThickObject", false)),
        TranslucencyMixAlbedoWithSubsurfaceColor: Some(json_bool(
            &v,
            "bTranslucencyMixAlbedoWithSubsurfaceColor",
            false,
        )),
        TranslucencySubsurfaceColor: Some(json_color3(
            &v,
            "cTranslucencySubsurfaceColor",
            [1.0, 1.0, 1.0],
        )),
        TranslucencyTransmissiveScale: Some(json_f32(&v, "fTranslucencyTransmissiveScale", 0.0)),
        TranslucencyTurbulence: Some(json_f32(&v, "fTranslucencyTurbulence", 0.0)),
        SpecularEnabled: json_bool_any(&v, &["bSpecularEnabled", "bSpecularEnable"], true),
        SpecularColor: json_color3(&v, "cSpecularColor", [1.0, 1.0, 1.0]),
        SpecularMult: json_f32(&v, "fSpecularMult", 1.0),
        Smoothness: json_f32(&v, "fSmoothness", 0.5),
        FresnelPower: json_f32(&v, "fFresnelPower", 5.0),
        WetnessControlSpecScale: json_f32(&v, "fWetnessControlSpecScale", -1.0),
        WetnessControlSpecPowerScale: json_f32(&v, "fWetnessControlSpecPowerScale", -1.0),
        WetnessControlSpecMinvar: json_f32(&v, "fWetnessControlSpecMinvar", -1.0),
        WetnessControlEnvMapScale: None,
        WetnessControlFresnelPower: json_f32(&v, "fWetnessControlFresnelPower", -1.0),
        WetnessControlMetalness: json_f32(&v, "fWetnessControlMetalness", -1.0),
        PBR: Some(json_bool(&v, "bPBR", false)),
        CustomPorosity: Some(json_bool(&v, "bCustomPorosity", false)),
        PorosityValue: Some(json_f32(&v, "fPorosityValue", 0.0)),
        RootMaterialPath: json_string(&v, "sRootMaterialPath"),
        AnisoLighting: json_bool(&v, "bAnisoLighting", false),
        EmitEnabled: json_bool(&v, "bEmitEnabled", false),
        EmittanceColor: Some(json_color3(&v, "cEmittanceColor", [1.0, 1.0, 1.0])),
        EmittanceMult: json_f32(&v, "fEmittanceMult", 1.0),
        ModelSpaceNormals: json_bool(&v, "bModelSpaceNormals", false),
        ExternalEmittance: json_bool(&v, "bExternalEmittance", false),
        LumEmittance: Some(json_f32(&v, "fLumEmittance", 0.0)),
        UseAdaptativeEmissive: Some(json_bool(&v, "bUseAdaptativeEmissive", false)),
        AdaptativeEmissive_ExposureOffset: Some(json_f32(
            &v,
            "fAdaptativeEmissive_ExposureOffset",
            0.0,
        )),
        AdaptativeEmissive_FinalExposureMin: Some(json_f32(
            &v,
            "fAdaptativeEmissive_FinalExposureMin",
            0.0,
        )),
        AdaptativeEmissive_FinalExposureMax: Some(json_f32(
            &v,
            "fAdaptativeEmissive_FinalExposureMax",
            0.0,
        )),
        BackLighting: None,
        ReceiveShadows: json_bool(&v, "bReceiveShadows", true),
        HideSecret: json_bool(&v, "bHideSecret", false),
        CastShadows: json_bool(&v, "bCastShadows", true),
        DissolveFade: json_bool(&v, "bDissolveFade", false),
        AssumeShadowmask: json_bool(&v, "bAssumeShadowmask", false),
        Glowmap: json_bool(&v, "bGlowmap", false),
        EnvironmentMappingWindow: None,
        EnvironmentMappingEye: None,
        Hair: json_bool(&v, "bHair", false),
        HairTintColor: json_color3(&v, "cHairTintColor", [0.0, 0.0, 0.0]),
        Tree: json_bool(&v, "bTree", false),
        Facegen: json_bool(&v, "bFacegen", false),
        SkinTint: json_bool(&v, "bSkinTint", false),
        Tessellate: json_bool(&v, "bTessellate", false),
        DisplacementTextureBias: None,
        DisplacementTextureScale: None,
        TessellationPnScale: None,
        TessellationBaseFactor: None,
        TessellationFadeDistance: None,
        GrayscaleToPaletteScale: json_f32(&v, "fGrayscaleToPaletteScale", 1.0),
        SkewSpecularAlpha: Some(json_bool(&v, "bSkewSpecularAlpha", false)),
        Terrain: Some(json_bool(&v, "bTerrain", false)),
        UnkInt1: None,
        TerrainThresholdFalloff: Some(json_f32(&v, "fTerrainThresholdFalloff", 0.0)),
        TerrainTilingDistance: Some(json_f32(&v, "fTerrainTilingDistance", 0.0)),
        TerrainRotationAngle: Some(json_f32(&v, "fTerrainRotationAngle", 0.0)),
    })
}

fn parse_json_bgem(data: &[u8]) -> Result<crate::bgem::BgemData, String> {
    let v: JsonValue = serde_json::from_slice(data).map_err(|e| e.to_string())?;
    if !v.is_object() {
        return Err("expected JSON object".to_owned());
    }
    Ok(crate::bgem::BgemData {
        header: json_material_header(&v, crate::bgem::BGEM_SIGNATURE, 20),
        BaseTexture: json_string(&v, "sBaseTexture"),
        GrayscaleTexture: json_string_any(&v, &["sGrayscaleTexture", "sGreyscaleTexture"]),
        EnvmapTexture: json_string(&v, "sEnvmapTexture"),
        NormalTexture: json_string(&v, "sNormalTexture"),
        EnvmapMaskTexture: json_string(&v, "sEnvmapMaskTexture"),
        SpecularTexture: json_optional_string(&v, "sSpecularTexture"),
        LightingTexture: json_optional_string(&v, "sLightingTexture"),
        GlowTexture: json_optional_string(&v, "sGlowTexture"),
        GlassRoughnessScratch: None,
        GlassDirtOverlay: None,
        GlassEnabled: None,
        GlassFresnelColor: None,
        GlassBlurScaleBase: None,
        GlassBlurScaleFactor: None,
        GlassRefractionScaleBase: None,
        EnvironmentMapping: Some(json_bool(&v, "bEnvironmentMapping", false)),
        EnvironmentMappingMaskScale: Some(json_f32(&v, "fEnvironmentMappingMaskScale", 1.0)),
        BloodEnabled: json_bool(&v, "bBloodEnabled", false),
        EffectLightingEnabled: json_bool(&v, "bEffectLightingEnabled", false),
        FalloffEnabled: json_bool(&v, "bFalloffEnabled", false),
        FalloffColorEnabled: json_bool(&v, "bFalloffColorEnabled", false),
        GrayscaleToPaletteAlpha: json_bool(&v, "bGrayscaleToPaletteAlpha", false),
        SoftEnabled: json_bool(&v, "bSoftEnabled", false),
        BaseColor: json_color3(&v, "cBaseColor", [1.0, 1.0, 1.0]),
        BaseColorScale: json_f32(&v, "fBaseColorScale", 1.0),
        FalloffStartAngle: json_f32(&v, "fFalloffStartAngle", 0.0),
        FalloffStopAngle: json_f32(&v, "fFalloffStopAngle", 0.0),
        FalloffStartOpacity: json_f32(&v, "fFalloffStartOpacity", 1.0),
        FalloffStopOpacity: json_f32(&v, "fFalloffStopOpacity", 0.0),
        LightingInfluence: json_f32(&v, "fLightingInfluence", 1.0),
        EnvmapMinLOD: json_u8(&v, "iEnvmapMinLOD", 0),
        SoftDepth: json_f32(&v, "fSoftDepth", 100.0),
        EmittanceColor: Some(json_color3(&v, "cEmittanceColor", [1.0, 1.0, 1.0])),
        AdaptativeEmissive_ExposureOffset: Some(json_f32(
            &v,
            "fAdaptativeEmissive_ExposureOffset",
            0.0,
        )),
        AdaptativeEmissive_FinalExposureMin: Some(json_f32(
            &v,
            "fAdaptativeEmissive_FinalExposureMin",
            0.0,
        )),
        AdaptativeEmissive_FinalExposureMax: Some(json_f32(
            &v,
            "fAdaptativeEmissive_FinalExposureMax",
            0.0,
        )),
        Glowmap: Some(json_bool(&v, "bGlowmap", false)),
        EffectPbrSpecular: Some(json_bool(&v, "bEffectPbrSpecular", false)),
    })
}

const DEFAULT_OUTSIDE: &str = "Shared/Cubemaps/mipblur_DefaultOutside1.dds";
const DEFAULT_DIELECTRIC: &str = "Shared/Cubemaps/mipblur_DefaultOutside1_dielectric.dds";
const CUBEMAP_COPPER: &str = "Shared/Cubemaps/Copper_e.dds";
const ORE_CORUNDUM: &str = "Shared/Cubemaps/Ore_Corun_e.dds";
const ORE_EBONY: &str = "Shared/Cubemaps/Ore_Ebony_e.dds";
const ORE_GOLD: &str = "Shared/Cubemaps/Ore_Gold_e.dds";
const ORE_IRON: &str = "Shared/Cubemaps/Ore_Iron_e.dds";
const ORE_MOONSTONE: &str = "Shared/Cubemaps/Ore_Moonstone_e.dds";
const ORE_OBSIDIAN: &str = "Shared/Cubemaps/Ore_Obsidian_e.dds";
const ORE_ORICHALCUM: &str = "Shared/Cubemaps/Ore_Orich_e.dds";
const ORE_QUICKSILVER: &str = "Shared/Cubemaps/Ore_Quicksilver_e.dds";
const ORE_SILVER: &str = "Shared/Cubemaps/Ore_Silver_e.dds";
const ORE_STEEL: &str = "Shared/Cubemaps/Ore_Steel_e.dds";

// Tinted cubemaps for named non-ore metals: soft outdoor variants, so statics reflect a blurred sky.
const OUT_BRONZE: &str = "Shared/Cubemaps/mipblur_DefaultOutside1_bronze.dds";
const OUT_COPPER: &str = "Shared/Cubemaps/mipblur_DefaultOutside1_copper.dds";
const METAL_CHROME: &str = "Shared/Cubemaps/MetalChrome01Cube_e.dds";

// Basename-matched hints for generic metal: folder names like "Iron_Mountain" would false-match on the full path.
const GENERIC_METAL_HINTS: &[&str] = &[
    "metal",
    "steel",
    "iron",
    "rebar",
    "girder",
    "guardrail",
    "railing",
    "railroad",
    "monorail",
    "scaffold",
    "ductwork",
    "pipe",
    "sheetmetal",
    "corrugated",
    "chainlink",
    "rusted",
    "rusty",
    "rust",
    "aluminum",
    "aluminium",
    "traincar",
    "boxcar",
    "locomotive",
    "flatbed",
    "trailer",
    "truck",
    "tanker",
    "hubcap",
    "wroughtiron",
    "fence",
    "gutter",
    "manhole",
];

fn source_path_uses_ore_material(path: &str) -> bool {
    path_has_any(
        path,
        &[
            "/ore/",
            "/ingotandore/",
            "/minerals/",
            "mineral_",
            "mineralwall_",
            "irradiatedore",
            "irradiated_ore",
        ],
    )
}

fn select_ore_cubemap(path: &str) -> Option<&'static str> {
    if !source_path_uses_ore_material(path) {
        return None;
    }
    if path_has_any(path, &["gold"]) {
        return Some(ORE_GOLD);
    }
    if path_has_any(path, &["silver"]) {
        return Some(ORE_SILVER);
    }
    if path_has_any(path, &["copper"]) {
        return Some(CUBEMAP_COPPER);
    }
    if path_has_any(path, &["iron"]) {
        return Some(ORE_IRON);
    }
    if path_has_any(path, &["steel"]) {
        return Some(ORE_STEEL);
    }
    if path_has_any(path, &["ebony"]) {
        return Some(ORE_EBONY);
    }
    if path_has_any(path, &["obsidian", "blacktitanium", "coal"]) {
        return Some(ORE_OBSIDIAN);
    }
    if path_has_any(path, &["moonstone"]) {
        return Some(ORE_MOONSTONE);
    }
    if path_has_any(path, &["orichalcum", "orich"]) {
        return Some(ORE_ORICHALCUM);
    }
    if path_has_any(path, &["quicksilver"]) {
        return Some(ORE_QUICKSILVER);
    }
    if path_has_any(path, &["corundum", "corun"]) {
        return Some(ORE_CORUNDUM);
    }
    Some(ORE_STEEL)
}

/// `(cubemap_path, env_mapping_mask_scale)`; `None` means no cubemap.
pub fn select_fo4_cubemap(source_path: &str) -> Option<(&'static str, f32)> {
    select_cubemap(source_path)
}

fn select_cubemap(source_path: &str) -> Option<(&'static str, f32)> {
    let lower = source_path.to_lowercase().replace('\\', "/");
    for seg in &["effects/", "interface/", "menu/", "sky/", "decals/"] {
        if lower.contains(seg) {
            return None;
        }
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if let Some(cubemap) = select_ore_cubemap(&lower) {
        return Some((cubemap, 1.0));
    }
    if lower.contains("/weapons/") || base.contains("weapon") {
        return Some((DEFAULT_OUTSIDE, 1.0));
    }
    if lower.contains("/armor/") || base.contains("armor") {
        return Some((DEFAULT_OUTSIDE, 1.0));
    }
    if lower.contains("/actors/") || base.contains("creature") {
        return Some((DEFAULT_DIELECTRIC, 0.3));
    }
    if base.contains("carpet") {
        return Some((DEFAULT_DIELECTRIC, 0.3));
    }
    if base.contains("bronze") || base.contains("brass") {
        return Some((OUT_BRONZE, 0.5));
    }
    if base.contains("copper") {
        return Some((OUT_COPPER, 0.5));
    }
    if base.contains("chrome") {
        return Some((METAL_CHROME, 0.5));
    }
    if lower.contains("/vehicles/") || GENERIC_METAL_HINTS.iter().any(|h| base.contains(h)) {
        return Some((DEFAULT_OUTSIDE, 0.3));
    }
    None
}

// BGEM (effect, glass) materials keep the default cubemap unless a hard exclusion drops them; only the
// metal tinting from `select_cubemap` is layered on top.
pub fn select_cubemap_bgem(source_path: &str) -> Option<(&'static str, f32)> {
    let lower = source_path.to_lowercase().replace('\\', "/");
    for seg in &["effects/", "interface/", "menu/", "sky/", "decals/"] {
        if lower.contains(seg) {
            return None;
        }
    }
    select_cubemap(source_path).or(Some((DEFAULT_OUTSIDE, 1.0)))
}

type BgsmPathOverrides = HashMap<String, Vec<(String, JsonValue)>>;

static BGSM_PATH_OVERRIDES: OnceLock<BgsmPathOverrides> = OnceLock::new();

fn bgsm_path_overrides() -> &'static BgsmPathOverrides {
    BGSM_PATH_OVERRIDES.get_or_init(|| {
        let parsed: HashMap<String, HashMap<String, JsonValue>> =
            serde_json::from_str(include_str!("fo76_fo4_bgsm_overrides.json"))
                .expect("embedded FO76-to-FO4 BGSM overrides must be valid JSON");

        parsed
            .into_iter()
            .filter_map(|(path, properties)| {
                let key = normalize_material_source_key(&path)?;
                key.ends_with(".bgsm")
                    .then(|| (key, properties.into_iter().collect()))
            })
            .collect()
    })
}

fn apply_bgsm_path_overrides(bgsm: &mut crate::bgsm::BgsmData, source_path: &str) {
    let Some(key) = normalize_material_source_key(source_path) else {
        return;
    };
    let Some(overrides) = bgsm_path_overrides().get(&key) else {
        return;
    };
    apply_bgsm_overrides(bgsm, overrides);
}

fn path_has_any(path: &str, hints: &[&str]) -> bool {
    hints.iter().any(|hint| path.contains(hint))
}

fn structural_root_material_template(path: &str) -> &'static str {
    if path_has_any(path, &["basicrough", "roughbasic"]) {
        return "template/basicrough.bgsm";
    }
    if path_has_any(path, &["basicsmooth", "smoothbasic"]) {
        return "template/basicsmooth.bgsm";
    }
    if path_has_any(path, &["defaultdim", " dim", "_dim", "dark"]) {
        return "template/DefaultTemplateDim_Wet.bgsm";
    }
    if path_has_any(path, &["vehiclebus", "/bus/", "bus_", "bus."]) {
        return "template/VehicleBusTemplate_Wet.bgsm";
    }
    if path_has_any(
        path,
        &["vehicle", "/vehicles/", "/cars/", "/truck", "/car/"],
    ) {
        return "template/VehicleTemplate_Wet.bgsm";
    }
    if path_has_any(path, &["capmetal", "capdetail", "/capsules/", "capsule"]) {
        return "template/CapMetalTemplate_Wet.bgsm";
    }
    if path_has_any(
        path,
        &["wrought", "railing", "standpipe", "streetlamp", "ironfence"],
    ) {
        return "template/WroughtIronMetalTemplate_Wet.bgsm";
    }
    if path_has_any(path, &["chrome", "polishedmetal"]) {
        return "template/MetalTemplate_Chrome.bgsm";
    }
    if path_has_any(path, &["brushed", "baremetal"]) {
        return "template/MetalTemplate_Brushed.bgsm";
    }
    if path_has_any(
        path,
        &["asphalt", "ashphalt", "parking", "road", "pavement"],
    ) {
        return "template/AsphaltTemplate_Wet.bgsm";
    }
    if path_has_any(path, &["crackedmud", "cracked_mud"]) {
        return "template/CrackedMudTemplate_Wet.bgsm";
    }
    if path_has_any(path, &["rockslab", "rock_slab", "fakerockslab"]) {
        return "template/RockSlabTemplate_Wet.bgsm";
    }
    if path_has_any(path, &["rock", "rocks/", "stone", "cliff", "boulder"]) {
        return "template/RockTemplate_Wet.bgsm";
    }
    if path_has_any(path, &["dirt", "mud", "soil", "gravel", "forestfloor"]) {
        return "template/DirtTemplate_Wet.bgsm";
    }
    if path_has_any(path, &["rubber", "tire", "tyre"]) {
        return "template/RubberTemplate_Wet.bgsm";
    }
    if path_has_any(path, &["felt", "hide", "leatherhide"]) {
        return "template/ClothTemplate_Felt_Wet.bgsm";
    }
    if path_has_any(path, &["wool"]) {
        return "template/ClothTemplate_Wool_Wet.bgsm";
    }
    if path_has_any(
        path,
        &["cloth", "fabric", "awning", "canvas", "cotton", "tarp"],
    ) {
        return "template/ClothTemplate_Cotton_Wet.bgsm";
    }
    if path_has_any(path, &["wood", "timber", "log", "bark", "stump"]) {
        return "template/WoodTemplate_Wet.bgsm";
    }
    if path_has_any(path, &["metal", "steel", "iron", "aluminum", "aluminium"]) {
        return "template/MetalTemplate_Wet.bgsm";
    }
    if path_has_any(path, &["brick"]) {
        return "template/BrickTemplate_Wet.bgsm";
    }
    if path_has_any(path, &["concrete", "cement", "plaster", "tile", "linoleum"]) {
        return "template/ConcreteTemplate_Wet.bgsm";
    }
    "template/defaultTemplate_wet.bgsm"
}

fn synthesize_root_material_path(
    source_path: &str,
    hair: bool,
    tree: bool,
    skin_tint: bool,
) -> String {
    let lower = source_path.to_lowercase().replace('\\', "/");
    if hair {
        return "template/defaultTemplate_wet.bgsm".to_owned();
    }
    if skin_tint {
        return "template/SkinTemplate_Wet.bgsm".to_owned();
    }
    if source_path_uses_ore_material(&lower) {
        return "template/defaultTemplate_wet.bgsm".to_owned();
    }
    if lower.contains("landscape/grass/") {
        return "Template/GrassTemplate_Wet.BGSM".to_owned();
    }
    if tree || lower.contains("landscape/plants/") || lower.contains("landscape/trees/") {
        return "Template/LeafTemplate_Wet.bgsm".to_owned();
    }

    let fname = lower.rsplit('/').next().unwrap_or(&lower);

    if lower.contains("/weapons/") || lower.contains("weapon") {
        if fname.contains("wood")
            || fname.contains("stock")
            || fname.contains("grip")
            || fname.contains("handle")
        {
            return "template/WeaponWoodTemplate_Wet.bgsm".to_owned();
        }
        if fname.contains("plastic") || fname.contains("polymer") || fname.contains("rubber") {
            return "template/WeaponPlasticTemplate_Wet.bgsm".to_owned();
        }
        return "template/WeaponMetalTemplate_Wet.bgsm".to_owned();
    }
    if lower.contains("/armor/") || lower.contains("armor") {
        return "template/ArmorTemplate_Wet.bgsm".to_owned();
    }
    if lower.contains("/clothes/") || lower.contains("/clothing/") {
        return "template/OutfitTemplate_Wet.bgsm".to_owned();
    }
    if lower.contains("/actors/") || lower.contains("creature") {
        return "template/CreatureTemplate_Wet.bgsm".to_owned();
    }
    let structural_cats = [
        "/architecture/",
        "/setdressing/",
        "/landscape/",
        "/construction/",
        "/furniture/",
        "/props/",
        "/vehicles/",
    ];
    if structural_cats.iter().any(|seg| lower.contains(seg)) {
        return structural_root_material_template(&lower).to_owned();
    }
    "template/defaultTemplate_wet.bgsm".to_owned()
}

fn source_path_uses_empty_root_material(source_path: &str) -> bool {
    source_path
        .to_lowercase()
        .replace('\\', "/")
        .contains("carpet")
}

fn apply_vegetation_material_defaults(bgsm: &mut crate::bgsm::BgsmData) {
    let root = bgsm
        .RootMaterialPath
        .replace('\0', "")
        .trim()
        .to_ascii_lowercase();
    if root.contains("leaftemplate_wet") {
        bgsm.BackLighting = Some(true);
        bgsm.BackLightPower = Some(0.25);
        bgsm.SubsurfaceLighting = Some(true);
        bgsm.SubsurfaceLightingRolloff = Some(2.0);
        bgsm.EnvmapTexture = Some(String::new());
        bgsm.header.env_mapping = Some(false);
    } else if root.contains("grasstemplate_wet") {
        bgsm.SubsurfaceLighting = Some(true);
        bgsm.EnvmapTexture = Some(String::new());
        bgsm.header.env_mapping = Some(false);
    }
}

const BGSM_VERSION_FO4: u32 = 2;
const BGEM_VERSION_FO4: u32 = 2;

/// FO4's previs only reads NonOccluder, which FO76 and Starfield rarely set on alpha-tested glass, grates or fences:
/// without it a broken window seals off the world behind it.
fn see_through_never_occludes(header: &mut crate::base::BaseHeader, source_game: Game, target_game: Game) {
    if source_game != target_game && (header.alpha_test || header.alpha_blend_mode0 != 0) {
        header.non_occluder = true;
    }
}

/// [`see_through_never_occludes`] for a material copied byte for byte.
fn mark_authored_see_through(mut bytes: Vec<u8>, source_game: Game, target_game: Game) -> Vec<u8> {
    // The header has one layout up to this flag in every BGSM and BGEM version.
    const NON_OCCLUDER_OFFSET: usize = 50;
    let header = crate::bgsm::parse(&bytes).map(|data| data.header).or_else(|_| crate::bgem::parse(&bytes).map(|data| data.header));
    if let Ok(mut header) = header {
        see_through_never_occludes(&mut header, source_game, target_game);
        bytes[NON_OCCLUDER_OFFSET] = u8::from(header.non_occluder);
    }
    bytes
}

pub fn downgrade_bgsm(
    bgsm: crate::bgsm::BgsmData,
    source_path: &str,
    source_game: Game,
    target_game: Game,
) -> crate::bgsm::BgsmData {
    downgrade_bgsm_with_metal(bgsm, source_path, source_game, target_game, None)
}

/// `metal`: the FO76 `_r` metal statistics, when the texture could be read.
pub fn downgrade_bgsm_with_metal(
    mut bgsm: crate::bgsm::BgsmData,
    source_path: &str,
    source_game: Game,
    target_game: Game,
    metal: Option<crate::fo76_envmap::MetalStats>,
) -> crate::bgsm::BgsmData {
    see_through_never_occludes(&mut bgsm.header, source_game, target_game);
    if material_model(target_game) != MaterialModel::SpecGloss {
        return bgsm;
    }
    if bgsm.header.version <= BGSM_VERSION_FO4 {
        if source_game == Game::Fo76 && target_game == Game::Fo4 {
            apply_bgsm_path_overrides(&mut bgsm, source_path);
        }
        normalize_bgsm_texture_slots(&mut bgsm);
        return bgsm;
    }
    let src_v = bgsm.header.version;

    if src_v > 2 {
        let clean_s = |s: &str| s.replace('\0', "").trim().to_owned();
        let clean_opt = |s: Option<&str>| s.unwrap_or("").replace('\0', "").trim().to_owned();

        let smoothspec_clean = clean_s(&bgsm.SmoothSpecTexture);
        let specular_clean = clean_opt(bgsm.SpecularTexture.as_deref());

        bgsm.SmoothSpecTexture = if smoothspec_clean.is_empty() && !specular_clean.is_empty() {
            rewrite_texture_path_fo76_to_fo4(&specular_clean)
        } else {
            smoothspec_clean
        };

        let lighting_clean = clean_opt(bgsm.LightingTexture.as_deref());
        let glow_clean = clean_opt(bgsm.GlowTexture.as_deref());
        let named_glow = source_bgsm_has_named_glow_texture(&bgsm);
        if suppress_fo76_bgsm_emittance(source_path, src_v) && bgsm.EmitEnabled && !named_glow {
            bgsm.EmitEnabled = false;
            bgsm.Glowmap = false;
            bgsm.GlowTexture = None;
            bgsm.EmittanceColor = None;
            bgsm.EmittanceMult = 1.0;
            bgsm.ExternalEmittance = false;
        } else if bgsm.EmitEnabled && !lighting_clean.is_empty() && glow_clean.is_empty() {
            bgsm.GlowTexture = Some(rewrite_texture_path_fo76_to_fo4(&lighting_clean));
            bgsm.Glowmap = true;
            if bgsm.EmittanceMult > 1.0 {
                bgsm.EmittanceMult = 1.0;
            }
        }
        // Without the flag FO4 ignores the glow map and emits across the whole surface.
        if source_game == Game::Fo76
            && target_game == Game::Fo4
            && source_path_has_named_glow_material(source_path)
            && !clean_opt(bgsm.GlowTexture.as_deref()).is_empty()
        {
            bgsm.Glowmap = true;
        }

        // Glow materials stay matte (their near-black albedo would make a cubemap read as grey chrome). Skin and facegen
        // materials never env-map: the flag builds an Envmap material the facegen skin path misreads, crashing on actor load.
        let cubemap = if (bgsm.Glowmap && bgsm.EmitEnabled) || bgsm.Facegen || bgsm.SkinTint {
            None
        } else {
            metal
                .as_ref()
                .and_then(crate::fo76_envmap::metal_envmap)
                .or_else(|| select_cubemap(source_path).map(|(c, s)| (c.to_owned(), s)))
        };
        bgsm.header.env_mapping = Some(cubemap.is_some());
        bgsm.header.env_mapping_mask_scale =
            Some(cubemap.as_ref().map(|(_, scale)| *scale).unwrap_or(1.0));
        bgsm.EnvmapTexture = Some(cubemap.map(|(c, _)| c).unwrap_or_default());
        bgsm.InnerLayerTexture = Some(String::new());
        bgsm.DisplacementTexture = Some(String::new());
    }

    if src_v >= 8 {
        let had_translucency = bgsm.Translucency.unwrap_or(false);
        bgsm.RimLighting = Some(false);
        bgsm.RimPower = Some(2.0);
        bgsm.BackLightPower = Some(0.0);
        bgsm.SubsurfaceLighting = Some(had_translucency);
        bgsm.SubsurfaceLightingRolloff = Some(bgsm.TranslucencyTransmissiveScale.unwrap_or(0.3));
    }

    bgsm.SpecularTexture = None;
    bgsm.LightingTexture = None;
    bgsm.FlowTexture = None;
    bgsm.DistanceFieldAlphaTexture = None;
    bgsm.Translucency = None;
    bgsm.TranslucencyThickObject = None;
    bgsm.TranslucencyMixAlbedoWithSubsurfaceColor = None;
    bgsm.TranslucencySubsurfaceColor = None;
    bgsm.TranslucencyTransmissiveScale = None;
    bgsm.TranslucencyTurbulence = None;

    // BackLighting field (present in v<8 only).
    if bgsm.BackLighting.is_none() {
        bgsm.BackLighting = Some(false);
    }

    // Removed at v>=10 and needed below; the other Wetness fields use -1.0 as the disabled sentinel, as vanilla FO4 does.
    if src_v >= 10 && bgsm.WetnessControlEnvMapScale.is_none() {
        bgsm.WetnessControlEnvMapScale = Some(-1.0);
    }

    // env_mapping and env_mapping_mask_scale are removed at v>=10 and needed below. Vanilla writes mask_scale=1.0
    // even when env_mapping is off; the shader treats 0.0 as fully masked out.
    if bgsm.header.env_mapping.is_none() {
        bgsm.header.env_mapping = Some(false);
    }
    if bgsm.header.env_mapping_mask_scale.is_none() {
        bgsm.header.env_mapping_mask_scale = Some(1.0);
    }

    let current_root = bgsm.RootMaterialPath.replace('\0', "").trim().to_owned();
    if bgsm.header.decal
        || bgsm.header.decal_nofade
        || source_path_uses_empty_root_material(source_path)
    {
        bgsm.RootMaterialPath.clear();
    } else if current_root.is_empty() {
        bgsm.RootMaterialPath =
            synthesize_root_material_path(source_path, bgsm.Hair, bgsm.Tree, bgsm.SkinTint);
    }
    apply_vegetation_material_defaults(&mut bgsm);

    if source_game == Game::Fo76 {
        bgsm.DiffuseTexture = rewrite_texture_path_fo76_to_fo4(&bgsm.DiffuseTexture);
        bgsm.NormalTexture = rewrite_texture_path_fo76_to_fo4(&bgsm.NormalTexture);
        bgsm.GreyscaleTexture = rewrite_texture_path_fo76_to_fo4(&bgsm.GreyscaleTexture);
        if let Some(t) = bgsm.GlowTexture.take() {
            bgsm.GlowTexture = Some(rewrite_texture_path_fo76_to_fo4(&t));
        }
        if let Some(t) = bgsm.WrinklesTexture.take() {
            bgsm.WrinklesTexture = Some(rewrite_texture_path_fo76_to_fo4(&t));
        }
    }

    if source_game == Game::Fo76 && target_game == Game::Fo4 {
        apply_bgsm_path_overrides(&mut bgsm, source_path);
    }

    // The Starfield bake writes its slots under the namespace its textures are shipped in; this would strip it.
    if source_game != Game::Starfield {
        normalize_bgsm_texture_slots(&mut bgsm);
    }

    bgsm.header.version = BGSM_VERSION_FO4;
    bgsm
}

/// FO76 static/object emittance is suppressed because FO4 applies it across the whole surface; effect and
/// decal material paths keep their emissive behavior.
pub fn source_bgsm_enables_fo4_glowmap(bgsm: &crate::bgsm::BgsmData, source_path: &str) -> bool {
    if source_bgsm_has_named_glow_texture(bgsm) {
        return true;
    }
    if suppress_fo76_bgsm_emittance(source_path, bgsm.header.version) {
        return false;
    }
    if bgsm.Glowmap {
        return true;
    }
    let has_text = |slot: &Option<String>| {
        slot.as_deref()
            .is_some_and(|t| !t.replace('\0', "").trim().is_empty())
    };
    bgsm.EmitEnabled && has_text(&bgsm.LightingTexture) && !has_text(&bgsm.GlowTexture)
}

pub fn source_bgsm_emits_in_fo4(bgsm: &crate::bgsm::BgsmData, source_path: &str) -> bool {
    source_bgsm_enables_fo4_glowmap(bgsm, source_path)
        || (bgsm.EmitEnabled && !suppress_fo76_bgsm_emittance(source_path, bgsm.header.version))
}

fn source_bgsm_has_named_glow_texture(bgsm: &crate::bgsm::BgsmData) -> bool {
    if !bgsm.EmitEnabled {
        return false;
    }
    let Some(lighting) = bgsm.LightingTexture.as_deref() else {
        return false;
    };
    let lighting = lighting.replace('\0', "");
    let filename = lighting
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(lighting.as_str())
        .to_ascii_lowercase();
    filename.contains("glow")
}

fn source_path_has_named_glow_material(source_path: &str) -> bool {
    let path = source_path.replace('\\', "/");
    let filename = path.rsplit('/').next().unwrap_or(path.as_str());
    let lower = filename.to_ascii_lowercase();
    let stem = lower.strip_suffix(".bgsm").unwrap_or(&lower);
    stem.rfind("glow").is_some_and(|index| {
        stem[index + "glow".len()..]
            .chars()
            .all(|ch| ch.is_ascii_digit())
    })
}

fn source_path_preserves_fo76_emittance(source_path: &str) -> bool {
    let path = source_path
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_ascii_lowercase();
    let relative = path.strip_prefix("materials/").unwrap_or(&path);
    // These Mothman skins tint an eye mask; suppressing emittance loses each variant's eye color.
    matches!(
        relative,
        "landscape/plants/mineral_ultracite01.bgsm"
            | "actors/mothman/mothman.bgsm"
            | "actors/mothman/mothman01.bgsm"
            | "actors/mothman/mothman02.bgsm"
            | "actors/mothman/mothmanwise.bgsm"
            | "actors/mothman/mothmanultracite.bgsm"
    )
}

fn suppress_fo76_bgsm_emittance(source_path: &str, source_version: u32) -> bool {
    if source_version <= BGSM_VERSION_FO4
        || source_path_has_named_glow_material(source_path)
        || source_path_preserves_fo76_emittance(source_path)
    {
        return false;
    }
    let path = source_path
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_ascii_lowercase();
    let relative = path.strip_prefix("materials/").unwrap_or(&path);
    !(relative.starts_with("effects/") || relative.starts_with("decals/"))
}

fn normalize_bgsm_texture_slots(bgsm: &mut crate::bgsm::BgsmData) {
    bgsm.DiffuseTexture = material_texture_slot_path(&bgsm.DiffuseTexture);
    bgsm.NormalTexture = material_texture_slot_path(&bgsm.NormalTexture);
    bgsm.SmoothSpecTexture = material_texture_slot_path(&bgsm.SmoothSpecTexture);
    bgsm.GreyscaleTexture = material_texture_slot_path(&bgsm.GreyscaleTexture);
    if let Some(t) = bgsm.GlowTexture.take() {
        bgsm.GlowTexture = Some(material_texture_slot_path(&t));
    }
    if let Some(t) = bgsm.EnvmapTexture.take() {
        bgsm.EnvmapTexture = Some(material_texture_slot_path(&t));
    }
    if let Some(t) = bgsm.WrinklesTexture.take() {
        bgsm.WrinklesTexture = Some(material_texture_slot_path(&t));
    }
}

pub fn repair_missing_fo76_smoothspec_from_specular(
    bgsm: &mut crate::bgsm::BgsmData,
    resolved_material_path: &Path,
    source_game: Game,
    target_game: Game,
) {
    if source_game != Game::Fo76 || target_game != Game::Fo4 {
        return;
    }
    let smooth = bgsm.SmoothSpecTexture.replace('\0', "").trim().to_owned();
    if smooth.is_empty() || texture_ref_exists_for_material(resolved_material_path, &smooth) {
        return;
    }
    let Some(specular) = bgsm
        .SpecularTexture
        .as_deref()
        .map(|value| value.replace('\0', "").trim().to_owned())
        .filter(|value| !value.is_empty())
    else {
        return;
    };
    if !texture_ref_exists_for_material(resolved_material_path, &specular) {
        return;
    }
    bgsm.SmoothSpecTexture = rewrite_texture_path_fo76_to_fo4(&specular);
}

/// A few FO76 materials were authored with the reflectance (`_r`) and lighting (`_l`) maps in each other's slot;
/// the lighting map's saturated green then tints the whole surface.
fn reflectance_and_lighting_swapped(bgsm: &crate::bgsm::BgsmData) -> bool {
    let stem = |path: &Option<String>| {
        path.as_deref().and_then(|p| p.trim_end_matches('\0').trim().to_ascii_lowercase().strip_suffix(".dds").map(str::to_owned))
    };
    match (stem(&bgsm.SpecularTexture), stem(&bgsm.LightingTexture)) {
        (Some(specular), Some(lighting)) => specular.strip_suffix("_l").is_some_and(|base| lighting.strip_suffix("_r") == Some(base)),
        _ => false,
    }
}

fn unswap_fo76_reflectance_and_lighting(bgsm: &mut crate::bgsm::BgsmData, source_game: Game) {
    if source_game == Game::Fo76 && reflectance_and_lighting_swapped(bgsm) {
        std::mem::swap(&mut bgsm.SpecularTexture, &mut bgsm.LightingTexture);
    }
}

fn unswap_authored_fo76_reflectance_and_lighting(bytes: &[u8], source_game: Game) -> Option<Vec<u8>> {
    if source_game != Game::Fo76 || !reflectance_and_lighting_swapped(&crate::bgsm::parse(bytes).ok()?) {
        return None;
    }
    // Specular and Lighting are the 7th and 8th texture strings of a BGSM newer than v2.
    let spans = crate::bgsm::texture_string_spans(bytes).ok()?;
    let (specular, lighting) = (spans.get(6)?.clone(), spans.get(7)?.clone());
    let mut out = bytes[..specular.start].to_vec();
    out.extend_from_slice(&bytes[lighting.clone()]);
    out.extend_from_slice(&bytes[specular.end..lighting.start]);
    out.extend_from_slice(&bytes[specular]);
    out.extend_from_slice(&bytes[lighting.end..]);
    Some(out)
}

/// Stops a FO76 material from emitting when its lighting mask is black. The converter writes no glow map for such a mask,
/// and FO4 draws a missing glow map as flat lavender light.
pub fn drop_unlit_fo76_emission(
    bgsm: &mut crate::bgsm::BgsmData,
    source_path: &str,
    resolved_material_path: &Path,
    source_game: Game,
    target_game: Game,
) {
    let is_set = |slot: &Option<String>| slot.as_deref().is_some_and(|s| !material_texture_slot_path(s).is_empty());
    if source_game != Game::Fo76
        || target_game != Game::Fo4
        || !bgsm.EmitEnabled
        || is_set(&bgsm.GlowTexture)
        || suppress_fo76_bgsm_emittance(source_path, bgsm.header.version)
    {
        return;
    }
    let lit = source_texture_path(resolved_material_path, bgsm.LightingTexture.as_deref().unwrap_or(""))
        .and_then(|path| crate::fo76_envmap::lighting_mask_has_light(&path));
    if lit == Some(false) {
        bgsm.EmitEnabled = false;
        bgsm.EmittanceColor = None;
    }
}

/// Metal share and F0 hue of the FO76 `_r` a v22 material names, read from the extracted
/// source tree beside the material. None when the texture is not on disk.
pub fn fo76_metal_stats_for_material(
    bgsm: &crate::bgsm::BgsmData,
    resolved_material_path: &Path,
    source_game: Game,
    target_game: Game,
) -> Option<crate::fo76_envmap::MetalStats> {
    if source_game != Game::Fo76 || target_game != Game::Fo4 || bgsm.header.version <= BGSM_VERSION_FO4 {
        return None;
    }
    let path = source_texture_path(resolved_material_path, bgsm.SpecularTexture.as_deref()?)?;
    crate::fo76_envmap::read_metal_stats(&path)
}

fn texture_ref_exists_for_material(resolved_material_path: &Path, texture_ref: &str) -> bool {
    source_texture_path(resolved_material_path, texture_ref).is_some_and(|path| source_vfs::is_file(&path))
}

fn source_texture_path(resolved_material_path: &Path, texture_ref: &str) -> Option<PathBuf> {
    let slot = material_texture_slot_path(texture_ref);
    if slot.is_empty() {
        return None;
    }
    Some(
        source_root_for_resolved_material(resolved_material_path)?
            .join("textures")
            .join(slot.replace('/', std::path::MAIN_SEPARATOR_STR)),
    )
}

fn source_root_for_resolved_material(resolved_material_path: &Path) -> Option<PathBuf> {
    for ancestor in resolved_material_path.ancestors() {
        if ancestor
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("materials"))
        {
            return ancestor.parent().map(Path::to_path_buf);
        }
    }
    None
}

pub fn downgrade_bgem(
    mut bgem: crate::bgem::BgemData,
    source_path: &str,
    source_game: Game,
    target_game: Game,
) -> crate::bgem::BgemData {
    see_through_never_occludes(&mut bgem.header, source_game, target_game);
    if material_model(target_game) != MaterialModel::SpecGloss {
        return bgem;
    }
    if bgem.header.version <= BGEM_VERSION_FO4 {
        normalize_bgem_texture_slots(&mut bgem);
        return bgem;
    }

    bgem.GlassRoughnessScratch = None;
    bgem.GlassDirtOverlay = None;
    bgem.GlassEnabled = None;
    bgem.GlassFresnelColor = None;
    bgem.GlassBlurScaleBase = None;
    bgem.GlassBlurScaleFactor = None;
    bgem.GlassRefractionScaleBase = None;

    // FO4's version keeps these in the header; left in the body only, glass lost its reflections.
    bgem.header.env_mapping = bgem.EnvironmentMapping;
    bgem.header.env_mapping_mask_scale = bgem.EnvironmentMappingMaskScale;

    if source_game == Game::Fo76 {
        bgem.BaseTexture = rewrite_texture_path_fo76_to_fo4(&bgem.BaseTexture);
        bgem.GrayscaleTexture = rewrite_texture_path_fo76_to_fo4(&bgem.GrayscaleTexture);
        bgem.NormalTexture = rewrite_texture_path_fo76_to_fo4(&bgem.NormalTexture);
        bgem.EnvmapMaskTexture = rewrite_texture_path_fo76_to_fo4(&bgem.EnvmapMaskTexture);
        if let Some(t) = bgem.SpecularTexture.take() {
            bgem.SpecularTexture = Some(rewrite_texture_path_fo76_to_fo4(&t));
        }
        if let Some(t) = bgem.LightingTexture.take() {
            bgem.LightingTexture = Some(rewrite_texture_path_fo76_to_fo4(&t));
        }
        if let Some(t) = bgem.GlowTexture.take() {
            bgem.GlowTexture = Some(rewrite_texture_path_fo76_to_fo4(&t));
        }
    }

    normalize_bgem_texture_slots(&mut bgem);

    bgem.header.version = BGEM_VERSION_FO4;
    bgem
}

fn normalize_bgem_texture_slots(bgem: &mut crate::bgem::BgemData) {
    bgem.BaseTexture = material_texture_slot_path(&bgem.BaseTexture);
    bgem.GrayscaleTexture = material_texture_slot_path(&bgem.GrayscaleTexture);
    bgem.EnvmapTexture = material_texture_slot_path(&bgem.EnvmapTexture);
    bgem.NormalTexture = material_texture_slot_path(&bgem.NormalTexture);
    bgem.EnvmapMaskTexture = material_texture_slot_path(&bgem.EnvmapMaskTexture);
    if let Some(t) = bgem.SpecularTexture.take() {
        bgem.SpecularTexture = Some(material_texture_slot_path(&t));
    }
    if let Some(t) = bgem.LightingTexture.take() {
        bgem.LightingTexture = Some(material_texture_slot_path(&t));
    }
    if let Some(t) = bgem.GlowTexture.take() {
        bgem.GlowTexture = Some(material_texture_slot_path(&t));
    }
}

fn namespace_texture_slot_path(path: &str, namespace: &str) -> String {
    if path.trim_end_matches('\0').trim().is_empty() {
        return String::new();
    }
    let namespace = namespace.trim().trim_matches(|c| c == '/' || c == '\\');
    if namespace.is_empty() {
        return path.to_owned();
    }
    let mut slot = material_texture_slot_path(path);
    let lower = slot.to_ascii_lowercase();
    let namespace_lower = namespace.to_ascii_lowercase();
    if is_shared_cubemap_texture_slot(&lower) {
        return slot;
    }
    if lower == namespace_lower || lower.starts_with(&format!("{namespace_lower}/")) {
        return slot;
    }
    slot = slot.trim_start_matches('/').to_owned();
    if slot.is_empty() {
        return slot;
    }
    format!("{namespace}/{slot}")
}

fn is_shared_cubemap_texture_slot(lower_slot: &str) -> bool {
    lower_slot
        .trim_start_matches(|c| c == '/' || c == '\\')
        .replace('\\', "/")
        .starts_with("shared/cubemaps/")
}

fn texture_namespace_key(path: &str) -> Option<String> {
    let slot = material_texture_slot_path(path);
    (!slot.is_empty()).then(|| format!("textures/{}", slot.to_ascii_lowercase()))
}

fn should_namespace_texture_slot(path: &str, texture_namespace_paths: &HashSet<String>) -> bool {
    texture_namespace_paths.is_empty()
        || texture_namespace_key(path).is_some_and(|key| texture_namespace_paths.contains(&key))
}

fn namespace_texture_slot_path_if_selected(
    path: &str,
    namespace: &str,
    texture_namespace_paths: &HashSet<String>,
) -> String {
    if should_namespace_texture_slot(path, texture_namespace_paths) {
        namespace_texture_slot_path(path, namespace)
    } else {
        material_texture_slot_path(path)
    }
}

fn namespace_bgsm_texture_slots(
    bgsm: &mut crate::bgsm::BgsmData,
    namespace: Option<&str>,
    texture_namespace_paths: &HashSet<String>,
) {
    let Some(namespace) = namespace.filter(|value| !value.trim().is_empty()) else {
        return;
    };
    bgsm.DiffuseTexture = namespace_texture_slot_path_if_selected(
        &bgsm.DiffuseTexture,
        namespace,
        texture_namespace_paths,
    );
    bgsm.NormalTexture = namespace_texture_slot_path_if_selected(
        &bgsm.NormalTexture,
        namespace,
        texture_namespace_paths,
    );
    bgsm.SmoothSpecTexture = namespace_texture_slot_path_if_selected(
        &bgsm.SmoothSpecTexture,
        namespace,
        texture_namespace_paths,
    );
    bgsm.GreyscaleTexture = namespace_texture_slot_path_if_selected(
        &bgsm.GreyscaleTexture,
        namespace,
        texture_namespace_paths,
    );
    if let Some(t) = bgsm.GlowTexture.take() {
        bgsm.GlowTexture = Some(namespace_texture_slot_path_if_selected(
            &t,
            namespace,
            texture_namespace_paths,
        ));
    }
    if let Some(t) = bgsm.EnvmapTexture.take() {
        bgsm.EnvmapTexture = Some(namespace_texture_slot_path_if_selected(
            &t,
            namespace,
            texture_namespace_paths,
        ));
    }
    if let Some(t) = bgsm.WrinklesTexture.take() {
        bgsm.WrinklesTexture = Some(namespace_texture_slot_path_if_selected(
            &t,
            namespace,
            texture_namespace_paths,
        ));
    }
}

fn namespace_bgem_texture_slots(
    bgem: &mut crate::bgem::BgemData,
    namespace: Option<&str>,
    texture_namespace_paths: &HashSet<String>,
) {
    let Some(namespace) = namespace.filter(|value| !value.trim().is_empty()) else {
        return;
    };
    bgem.BaseTexture = namespace_texture_slot_path_if_selected(
        &bgem.BaseTexture,
        namespace,
        texture_namespace_paths,
    );
    bgem.GrayscaleTexture = namespace_texture_slot_path_if_selected(
        &bgem.GrayscaleTexture,
        namespace,
        texture_namespace_paths,
    );
    bgem.EnvmapTexture = namespace_texture_slot_path_if_selected(
        &bgem.EnvmapTexture,
        namespace,
        texture_namespace_paths,
    );
    bgem.NormalTexture = namespace_texture_slot_path_if_selected(
        &bgem.NormalTexture,
        namespace,
        texture_namespace_paths,
    );
    bgem.EnvmapMaskTexture = namespace_texture_slot_path_if_selected(
        &bgem.EnvmapMaskTexture,
        namespace,
        texture_namespace_paths,
    );
    if let Some(t) = bgem.SpecularTexture.take() {
        bgem.SpecularTexture = Some(namespace_texture_slot_path_if_selected(
            &t,
            namespace,
            texture_namespace_paths,
        ));
    }
    if let Some(t) = bgem.LightingTexture.take() {
        bgem.LightingTexture = Some(namespace_texture_slot_path_if_selected(
            &t,
            namespace,
            texture_namespace_paths,
        ));
    }
    if let Some(t) = bgem.GlowTexture.take() {
        bgem.GlowTexture = Some(namespace_texture_slot_path_if_selected(
            &t,
            namespace,
            texture_namespace_paths,
        ));
    }
}

fn authored_texture_spans(bytes: &[u8]) -> Option<Vec<std::ops::Range<usize>>> {
    let signature = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
    match signature {
        crate::bgsm::BGSM_SIGNATURE => crate::bgsm::texture_string_spans(bytes).ok(),
        crate::bgem::BGEM_SIGNATURE => crate::bgem::texture_string_spans(bytes).ok(),
        _ => None,
    }
}

fn span_text(bytes: &[u8], span: &std::ops::Range<usize>) -> Option<String> {
    std::str::from_utf8(&bytes[span.start + 4..span.end])
        .ok()
        .map(str::to_owned)
}

/// Every texture path string of a BGSM/BGEM as authored, empty slots included.
pub fn authored_material_texture_paths(bytes: &[u8]) -> Vec<String> {
    authored_texture_spans(bytes)
        .unwrap_or_default()
        .iter()
        .filter_map(|span| span_text(bytes, span))
        .collect()
}

fn namespace_authored_texture_path(
    raw: &str,
    namespace: &str,
    texture_namespace_paths: &HashSet<String>,
) -> Option<String> {
    let body = raw.trim_end_matches('\0');
    if !should_namespace_texture_slot(body, texture_namespace_paths) {
        return None;
    }
    let slot = material_texture_slot_path(body);
    let namespaced = namespace_texture_slot_path(body, namespace);
    if slot.is_empty() || namespaced == slot {
        return None;
    }
    let separator = if body.contains('\\') { "\\" } else { "/" };
    let slot_start = body
        .len()
        .checked_sub(slot.len())
        .filter(|&start| body.is_char_boundary(start) && body[start..].replace('\\', "/") == slot);
    let rewritten = match slot_start {
        Some(start) => format!(
            "{}{}{separator}{}",
            &body[..start],
            namespace.trim().trim_matches(|c| c == '/' || c == '\\'),
            &body[start..]
        ),
        None => namespaced.replace('/', separator),
    };
    Some(format!("{rewritten}{}", &raw[body.len()..]))
}

/// Relocated textures are renamed by splicing their length-prefixed strings; every other byte stays as FO76 wrote it.
pub fn namespace_authored_material_textures(
    bytes: &[u8],
    namespace: Option<&str>,
    texture_namespace_paths: &HashSet<String>,
) -> Option<Vec<u8>> {
    let namespace = namespace.filter(|value| !value.trim().is_empty())?;
    let spans = authored_texture_spans(bytes)?;
    let mut out = Vec::with_capacity(bytes.len());
    let mut copied_to = 0;
    for span in &spans {
        let Some(rewritten) = span_text(bytes, span).and_then(|raw| {
            namespace_authored_texture_path(&raw, namespace, texture_namespace_paths)
        }) else {
            continue;
        };
        out.extend_from_slice(&bytes[copied_to..span.start]);
        out.extend_from_slice(&(rewritten.len() as u32).to_le_bytes());
        out.extend_from_slice(rewritten.as_bytes());
        copied_to = span.end;
    }
    if copied_to == 0 {
        return None;
    }
    out.extend_from_slice(&bytes[copied_to..]);
    Some(out)
}

/// Points an authored BGSM's RootMaterialPath at its relocated copy, keeping the authored
/// spelling, separators and terminator; `None` when the root is not one of `relocation`'s.
pub fn relocate_authored_root_material(
    bytes: &[u8],
    relocation: &RootMaterialRelocation,
) -> Option<Vec<u8>> {
    let namespace = relocation
        .namespace
        .trim()
        .trim_matches(|c| c == '/' || c == '\\');
    if namespace.is_empty() {
        return None;
    }
    let span = crate::bgsm::root_material_span(bytes).ok()?;
    let raw = span_text(bytes, &span)?;
    let body = raw.trim_end_matches('\0');
    let key = body.replace('\\', "/").to_ascii_lowercase();
    let (materials_root, key) = match key.strip_prefix("materials/") {
        Some(rest) => ("materials/".len(), rest),
        None => (0, key.as_str()),
    };
    if !relocation.relocated.contains(key) {
        return None;
    }
    let separator = if body.contains('\\') { "\\" } else { "/" };
    let rewritten = format!(
        "{}{namespace}{separator}{}{}",
        &body[..materials_root],
        &body[materials_root..],
        &raw[body.len()..]
    );
    let mut out = Vec::with_capacity(bytes.len() + namespace.len() + 1);
    out.extend_from_slice(&bytes[..span.start]);
    out.extend_from_slice(&(rewritten.len() as u32).to_le_bytes());
    out.extend_from_slice(rewritten.as_bytes());
    out.extend_from_slice(&bytes[span.end..]);
    Some(out)
}

/// Mirrors Python's `_asset_data_subpath` plus unprefixed output path normalization.
fn asset_output_subpath(
    source_path: &str,
    _asset_prefix: &str,
    output_subpath: Option<&str>,
) -> String {
    if let Some(subpath) = output_subpath {
        let clean = subpath.replace('\\', "/").trim_matches('/').to_owned();
        if !clean.is_empty() {
            return clean;
        }
    }
    let norm = source_path.replace('\\', "/");
    let lower = norm.to_lowercase();

    let with_root = if lower.starts_with("materials/") {
        norm.clone()
    } else {
        format!("Materials/{}", norm)
    };

    let mut parts = with_root.splitn(3, '/');
    let root = match parts.next() {
        Some(r) => r,
        None => return with_root,
    };
    let second = match parts.next() {
        Some(s) => s,
        None => return with_root,
    };

    if mk_core::asset_path::is_known_asset_prefix(second) {
        return match parts.next() {
            Some(rest) => format!("{root}/{rest}"),
            None => root.to_owned(),
        };
    }

    with_root
}

fn apply_bgsm_overrides(bgsm: &mut crate::bgsm::BgsmData, overrides: &[(String, JsonValue)]) {
    for (key, val) in overrides {
        match key.as_str() {
            "bCastShadows" | "CastShadows" => {
                if let Some(b) = val.as_bool() {
                    bgsm.CastShadows = b;
                }
            }
            "bReceiveShadows" | "ReceiveShadows" => {
                if let Some(b) = val.as_bool() {
                    bgsm.ReceiveShadows = b;
                }
            }
            "bTwoSided" | "TwoSided" => {
                if let Some(b) = val.as_bool() {
                    bgsm.header.two_sided = b;
                }
            }
            "bDecal" | "Decal" => {
                if let Some(b) = val.as_bool() {
                    bgsm.header.decal = b;
                }
            }
            "bGlowmap" | "Glowmap" => {
                if let Some(b) = val.as_bool() {
                    bgsm.Glowmap = b;
                }
            }
            "bEmitEnabled" | "EmitEnabled" => {
                if let Some(b) = val.as_bool() {
                    bgsm.EmitEnabled = b;
                }
            }
            "sEnvmapTexture" | "EnvmapTexture" => {
                if let Some(value) = val.as_str() {
                    bgsm.EnvmapTexture = Some(value.to_owned());
                }
            }
            "sSmoothSpecTexture" | "SmoothSpecTexture" => {
                if let Some(value) = val.as_str() {
                    bgsm.SmoothSpecTexture = value.to_owned();
                }
            }
            "bEnvironmentMapping" | "EnvironmentMapping" | "env_mapping" => {
                if let Some(value) = val.as_bool() {
                    bgsm.header.env_mapping = Some(value);
                }
            }
            "fEnvironmentMappingMaskScale"
            | "EnvironmentMappingMaskScale"
            | "env_mapping_mask_scale" => {
                if let Some(value) = val.as_f64() {
                    bgsm.header.env_mapping_mask_scale = Some(value as f32);
                }
            }
            _ => {}
        }
    }
}

/// Translates a .mat / CDB-ref asset into BGSM bytes via the CDB file. A lookup miss or unsupported
/// projection returns `None`, so callers fall back to copy-as-is.
fn cdb_to_bgsm_bytes(cdb_path: &Path, source_path: &str) -> Option<Vec<u8>> {
    crate::cdb_to_bgsm::cdb_to_bgsm(cdb_path, source_path).ok()
}

enum MatOutcome {
    Converted,
    Skipped,
    Warning(String),
}

/// One material's conversion. A converted material's file is left to the caller: write `output`, then pass
/// the result to [`ConvertResult::written`].
pub struct ConvertResult {
    outcome: MatOutcome,
    log: Option<String>,
    pub output: Option<MaterialOutput>,
    /// Textures a Starfield material bake writes beside `output`: (`<mod>/data/...`, DDS bytes).
    pub textures: Vec<(PathBuf, Vec<u8>)>,
}

pub struct MaterialOutput {
    /// Absolute: `<mod>/data/<subpath>`.
    pub path: PathBuf,
    pub write: MaterialWrite,
    /// The warning prefix when the write fails (`<prefix>: <error>`).
    failure: String,
}

pub enum MaterialWrite {
    Bytes(Vec<u8>),
    Copy(PathBuf),
    Existing,
}

impl ConvertResult {
    pub fn is_plain_output(&self) -> bool {
        matches!(self.outcome, MatOutcome::Converted | MatOutcome::Skipped) && self.log.is_none() && self.output.is_some()
    }

    pub fn cached(out_path: &Path) -> Self {
        kept_existing(out_path)
    }

    /// A failed write turns a converted material into a warning (and drops its info log).
    pub fn written(mut self, result: Result<(), String>) -> Self {
        if let (Err(error), Some(output)) = (result, &self.output) {
            if matches!(self.outcome, MatOutcome::Converted) {
                self.outcome = MatOutcome::Warning(format!("{}: {error}", output.failure));
                self.log = None;
            }
        }
        // The stage keeps every result until its last job; a full Starfield run bakes 116 GB of DDS.
        self.textures = Vec::new();
        if let Some(MaterialOutput { write: MaterialWrite::Bytes(bytes), .. }) = &mut self.output {
            *bytes = Vec::new();
        }
        self
    }

    fn write_loose(self) -> Self {
        let result = match self.output.as_ref().map(|output| (&output.path, &output.write)) {
            Some((path, MaterialWrite::Bytes(bytes))) => write_bytes(path, bytes).map_err(|e| e.to_string()),
            Some((path, MaterialWrite::Copy(source))) => copy_file(source, path).map_err(|e| e.to_string()),
            Some((_, MaterialWrite::Existing)) | None => Ok(()),
        };
        let result = result.and_then(|()| {
            self.textures.iter().try_for_each(|(path, bytes)| write_bytes(path, bytes).map_err(|e| e.to_string()))
        });
        self.written(result)
    }
}

/// Normalizes `source_path` into the lookup key of `source_path_overrides` (lowercase, `/`-separated,
/// `materials/`-prefixed, `.bgsm`/`.bgem` only).
fn normalize_material_source_key(value: &str) -> Option<String> {
    let raw = value.trim().trim_matches('\0').replace('\\', "/");
    if raw.is_empty() || raw.starts_with("//") {
        return None;
    }
    let mut path = raw.trim_start_matches('/').to_ascii_lowercase();
    if let Some((_, rest)) = path.split_once("/data/") {
        path = rest.to_string();
    } else if let Some(rest) = path.strip_prefix("data/") {
        path = rest.to_string();
    } else {
        let bytes = path.as_bytes();
        let win_abs = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/';
        if win_abs || path.contains(':') {
            return None;
        }
    }
    let parts: Vec<&str> = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.is_empty() || parts.iter().any(|p| *p == "..") {
        return None;
    }
    let rel = parts.join("/");
    let rel = if rel.starts_with("materials/") {
        rel
    } else {
        format!("materials/{rel}")
    };
    (rel.ends_with(".bgsm") || rel.ends_with(".bgem") || rel.ends_with(".mat")).then_some(rel)
}

fn resolve_override_source(source_extracted: &Path, data_relative: &str) -> Option<PathBuf> {
    let rel = data_relative.replace('/', std::path::MAIN_SEPARATOR_STR);
    let candidates = [
        source_extracted.join(&rel),
        source_extracted.join("Data").join(&rel),
    ];
    candidates.into_iter().find(|c| source_vfs::is_file(&c))
}

/// Repoints each matching entry's `resolved_path` at its override replacement. `source_path` (and so
/// the output location) is unchanged: the placeholder path stays, its bytes come from the real material.
fn apply_source_path_overrides(
    entries: &mut [MaterialEntry],
    overrides: &HashMap<String, String>,
    source_extracted: &Path,
) {
    for entry in entries.iter_mut() {
        let Some(key) = normalize_material_source_key(&entry.source_path) else {
            continue;
        };
        let Some(replacement) = overrides.get(&key) else {
            continue;
        };
        if let Some(resolved) = resolve_override_source(source_extracted, replacement) {
            entry.resolved_path = resolved.to_string_lossy().to_string();
        }
    }
}

fn enumerate_source_materials(source_extracted: &Path, include_mat: bool) -> Vec<MaterialEntry> {
    let mut out = Vec::new();
    collect_material_files(
        &source_extracted.join("Materials"),
        source_extracted,
        &mut out,
        include_mat,
    );
    out.sort_by(|a, b| {
        a.source_path
            .to_lowercase()
            .cmp(&b.source_path.to_lowercase())
    });
    out
}

fn collect_material_files(
    dir: &Path,
    source_root: &Path,
    out: &mut Vec<MaterialEntry>,
    include_mat: bool,
) {
    let Ok(entries) = source_vfs::read_dir(dir) else {
        return;
    };
    for path in entries {
        if source_vfs::is_dir(&path) {
            collect_material_files(&path, source_root, out, include_mat);
            continue;
        }
        let is_material = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| {
                let e = e.to_ascii_lowercase();
                e == "bgsm" || e == "bgem" || (include_mat && e == "mat")
            })
            .unwrap_or(false);
        if !is_material {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(source_root) {
            out.push(MaterialEntry {
                source_path: rel.to_string_lossy().replace('\\', "/"),
                resolved_path: path.to_string_lossy().to_string(),
                is_cdb_ref: false,
                output_subpath: None,
                texture_namespace: None,
                texture_namespace_paths: HashSet::new(),
            });
        }
    }
}

fn has_explicit_output_subpath(entry: &MaterialEntry) -> bool {
    entry
        .output_subpath
        .as_deref()
        .map(|subpath| {
            !subpath
                .replace('\\', "/")
                .trim_matches('/')
                .trim()
                .is_empty()
        })
        .unwrap_or(false)
}

fn convert_one(
    entry: &MaterialEntry,
    mod_path: &Path,
    source_game: Game,
    target_game: Game,
    asset_prefix: &str,
    cdb_path: Option<&Path>,
    overwrite_existing: bool,
    bgsm_default_overrides: &[(String, JsonValue)],
    target_dirs: &[PathBuf],
    target_asset_paths: &HashSet<String>,
    base_overwrite_prefixes: &[String],
    base_overwrite_paths: &HashSet<String>,
    copy_as_authored: bool,
    root_material_relocation: Option<&RootMaterialRelocation>,
) -> ConvertResult {
    let lower = entry.source_path.to_lowercase();
    let is_mat = entry.is_cdb_ref || lower.ends_with(".mat");
    let starfield_to_fo4 = source_game == Game::Starfield && target_game == Game::Fo4;
    if (entry.resolved_path.is_empty() || !source_vfs::is_file(&Path::new(&entry.resolved_path)))
        && !(starfield_to_fo4 && is_mat && cdb_path.is_some_and(source_vfs::is_file))
    {
        return ConvertResult {
            outcome: MatOutcome::Warning(format!(
                "[ERROR] Material not found: {}",
                entry.source_path
            )),
            log: None,
            output: None,
            textures: Vec::new(),
        };
    }
    let resolved = Path::new(&entry.resolved_path);

    let mut subpath = asset_output_subpath(
        &entry.source_path,
        asset_prefix,
        entry.output_subpath.as_deref(),
    );
    let starfield_material = (starfield_to_fo4 && is_mat).then(|| {
        cdb_path
            .ok_or_else(|| "Starfield materials database is required".to_string())
            .and_then(|cdb| crate::cdb_to_bgsm::project_material(cdb, &entry.source_path))
    });
    if let Some(material) = &starfield_material {
        let effect = material.as_ref().is_ok_and(|material| material.surface.effect);
        subpath = crate::sf_mat_bake::output_material_path(&subpath, effect);
    }
    let out_path = mod_path.join("data").join(&subpath);

    let target_key = normalize_target_asset_key(&subpath);
    let base_owned = target_asset_paths.contains(&target_key)
        || (!target_dirs.is_empty() && target_dirs.iter().any(|t| source_vfs::is_file(&t.join(&subpath))));
    if base_owned
        && !path_is_base_overwrite_allowed(&subpath, base_overwrite_prefixes)
        && !base_overwrite_paths.contains(&target_key)
    {
        return ConvertResult {
            outcome: MatOutcome::Skipped,
            log: None,
            output: None,
            textures: Vec::new(),
        };
    }

    let lower_source = entry.source_path.to_lowercase();
    let legacy_leftover = copy_as_authored
        && lower_source.ends_with(".bgsm")
        && source_vfs::read(resolved)
            .ok()
            .and_then(|bytes| crate::bgsm::parse(&bytes).ok())
            .is_some_and(|data| crate::bgsm::has_legacy_smoothspec(&data));
    if copy_as_authored
        && !legacy_leftover
        && (lower_source.ends_with(".bgsm") || lower_source.ends_with(".bgem"))
    {
        let authored = match source_vfs::read(resolved) {
            Ok(bytes) => bytes,
            Err(e) => {
                return ConvertResult {
                    outcome: MatOutcome::Warning(format!(
                        "[ERROR] Read failed {}: {e}",
                        resolved.display()
                    )),
                    log: None,
                    output: None,
                    textures: Vec::new(),
                };
            }
        };
        let authored = unswap_authored_fo76_reflectance_and_lighting(&authored, source_game).unwrap_or(authored);
        let authored = namespace_authored_material_textures(
            &authored,
            entry.texture_namespace.as_deref(),
            &entry.texture_namespace_paths,
        )
        .unwrap_or(authored);
        let authored = root_material_relocation
            .and_then(|relocation| relocate_authored_root_material(&authored, relocation))
            .unwrap_or(authored);
        let authored = mark_authored_see_through(authored, source_game, target_game);
        // The usual signature check would keep a converted file from an earlier run.
        if source_vfs::read(&out_path).ok().as_deref() == Some(authored.as_slice()) {
            return kept_existing(&out_path);
        }
        return converted_to(
            &out_path,
            MaterialWrite::Bytes(authored),
            format!("[ERROR] Copy failed {} → {}", resolved.display(), out_path.display()),
            None,
        );
    }

    // Reprocess stale outputs copied from JSON/text pseudo-materials.
    if !overwrite_existing
        && source_vfs::exists(&out_path)
        && existing_output_matches_signature(
            &out_path,
            if starfield_to_fo4 && is_mat {
                &subpath
            } else {
                &entry.source_path
            },
            source_game,
            target_game,
        )
    {
        return kept_existing(&out_path);
    }

    if is_mat {
        if starfield_to_fo4 {
            // The CDB sits at `<extracted>/Materials/materialsbeta.cdb`; textures resolve beside it.
            let source_root = cdb_path.and_then(Path::parent).and_then(Path::parent).unwrap_or(Path::new(""));
            let converted = starfield_material.expect("projected above").and_then(|material| {
                crate::sf_mat_bake::convert(
                    &material,
                    source_root,
                    &entry.source_path,
                    entry.texture_namespace.as_deref().unwrap_or(""),
                )
            });
            return match converted {
                Ok(converted) => {
                    // The bake already placed every slot under the namespace.
                    let none = HashSet::new();
                    let mut result = match &converted.material {
                        crate::sf_mat_bake::SfMaterial::Bgsm(bgsm) => write_bgsm(
                            &downgrade_bgsm(bgsm.clone(), &entry.source_path, source_game, target_game),
                            &out_path,
                            bgsm_default_overrides,
                            None,
                            &none,
                        ),
                        crate::sf_mat_bake::SfMaterial::Bgem(bgem) => write_bgem(bgem, &out_path, None, &none),
                    };
                    let data = mod_path.join("data");
                    result.textures = converted.textures.into_iter().map(|texture| (data.join(&texture.path), texture.bytes)).collect();
                    if !converted.warnings.is_empty() {
                        result.log = Some(format!("[WARN] {}: {}", entry.source_path, converted.warnings.join("; ")));
                    }
                    result
                }
                Err(error) => ConvertResult {
                    outcome: MatOutcome::Warning(format!(
                        "[ERROR] Starfield material conversion failed {}: {error}",
                        entry.source_path
                    )),
                    log: None,
                    output: None,
                    textures: Vec::new(),
                },
            };
        }
        if let Some(cdb) = cdb_path {
            if let Some(bgsm_bytes) = cdb_to_bgsm_bytes(cdb, &entry.source_path) {
                match crate::bgsm::parse(&bgsm_bytes) {
                    Ok(bgsm) => {
                        let bgsm =
                            downgrade_bgsm(bgsm, &entry.source_path, source_game, target_game);
                        return write_bgsm(
                            &bgsm,
                            &out_path,
                            bgsm_default_overrides,
                            entry.texture_namespace.as_deref(),
                            &entry.texture_namespace_paths,
                        );
                    }
                    Err(e) => {
                        return copy_as_is(
                            resolved,
                            &out_path,
                            &format!(
                                "[WARN] CDB BGSM parse error, copying as-is: {}: {e}",
                                entry.source_path
                            ),
                        );
                    }
                }
            }
        }
        return copy_as_is(
            resolved,
            &out_path,
            &format!("[INFO] .mat copied as-is (no CDB): {}", entry.source_path),
        );
    }

    if lower.ends_with(".bgsm") {
        let data = match source_vfs::read(resolved) {
            Ok(d) => d,
            Err(e) => {
                return ConvertResult {
                    outcome: MatOutcome::Warning(format!(
                        "[ERROR] Read failed {}: {e}",
                        entry.source_path
                    )),
                    log: None,
                    output: None,
                    textures: Vec::new(),
                };
            }
        };
        match crate::bgsm::parse(&data) {
            Ok(mut bgsm) => {
                unswap_fo76_reflectance_and_lighting(&mut bgsm, source_game);
                repair_missing_fo76_smoothspec_from_specular(
                    &mut bgsm,
                    resolved,
                    source_game,
                    target_game,
                );
                drop_unlit_fo76_emission(&mut bgsm, &entry.source_path, resolved, source_game, target_game);
                let metal = fo76_metal_stats_for_material(&bgsm, resolved, source_game, target_game);
                let bgsm = downgrade_bgsm_with_metal(
                    bgsm,
                    &entry.source_path,
                    source_game,
                    target_game,
                    metal,
                );
                return write_bgsm(
                    &bgsm,
                    &out_path,
                    bgsm_default_overrides,
                    entry.texture_namespace.as_deref(),
                    &entry.texture_namespace_paths,
                );
            }
            Err(e) => match parse_json_bgsm(&data) {
                Ok(mut bgsm) => {
                    repair_missing_fo76_smoothspec_from_specular(
                        &mut bgsm,
                        resolved,
                        source_game,
                        target_game,
                    );
                    drop_unlit_fo76_emission(&mut bgsm, &entry.source_path, resolved, source_game, target_game);
                    let metal =
                        fo76_metal_stats_for_material(&bgsm, resolved, source_game, target_game);
                    let bgsm = downgrade_bgsm_with_metal(
                        bgsm,
                        &entry.source_path,
                        source_game,
                        target_game,
                        metal,
                    );
                    let mut result = write_bgsm(
                        &bgsm,
                        &out_path,
                        bgsm_default_overrides,
                        entry.texture_namespace.as_deref(),
                        &entry.texture_namespace_paths,
                    );
                    if matches!(result.outcome, MatOutcome::Converted) {
                        result.log =
                            Some(format!("[INFO] JSON BGSM converted: {}", entry.source_path));
                    }
                    return result;
                }
                Err(json_error) => {
                    remove_invalid_output(&out_path);
                    return ConvertResult {
                        outcome: MatOutcome::Warning(format!(
                            "[ERROR] BGSM parse failed: {}: {e}; JSON fallback failed: {json_error}",
                            entry.source_path
                        )),
                        log: None,
                        output: None,
                        textures: Vec::new(),
                    };
                }
            },
        }
    }

    if lower.ends_with(".bgem") {
        let data = match source_vfs::read(resolved) {
            Ok(d) => d,
            Err(e) => {
                return ConvertResult {
                    outcome: MatOutcome::Warning(format!(
                        "[ERROR] Read failed {}: {e}",
                        entry.source_path
                    )),
                    log: None,
                    output: None,
                    textures: Vec::new(),
                };
            }
        };
        match crate::bgem::parse(&data) {
            Ok(bgem) => {
                let bgem = downgrade_bgem(bgem, &entry.source_path, source_game, target_game);
                return write_bgem(
                    &bgem,
                    &out_path,
                    entry.texture_namespace.as_deref(),
                    &entry.texture_namespace_paths,
                );
            }
            Err(e) => match parse_json_bgem(&data) {
                Ok(bgem) => {
                    let bgem = downgrade_bgem(bgem, &entry.source_path, source_game, target_game);
                    let mut result = write_bgem(
                        &bgem,
                        &out_path,
                        entry.texture_namespace.as_deref(),
                        &entry.texture_namespace_paths,
                    );
                    if matches!(result.outcome, MatOutcome::Converted) {
                        result.log =
                            Some(format!("[INFO] JSON BGEM converted: {}", entry.source_path));
                    }
                    return result;
                }
                Err(json_error) => {
                    remove_invalid_output(&out_path);
                    return ConvertResult {
                        outcome: MatOutcome::Warning(format!(
                            "[ERROR] BGEM parse failed: {}: {e}; JSON fallback failed: {json_error}",
                            entry.source_path
                        )),
                        log: None,
                        output: None,
                        textures: Vec::new(),
                    };
                }
            },
        }
    }

    copy_as_is(
        resolved,
        &out_path,
        &format!(
            "[INFO] Material copied as-is (unknown format): {}",
            entry.source_path
        ),
    )
}

fn write_bgsm(
    bgsm: &crate::bgsm::BgsmData,
    out_path: &Path,
    overrides: &[(String, JsonValue)],
    texture_namespace: Option<&str>,
    texture_namespace_paths: &HashSet<String>,
) -> ConvertResult {
    let mut bgsm = bgsm.clone();
    apply_bgsm_overrides(&mut bgsm, overrides);
    namespace_bgsm_texture_slots(&mut bgsm, texture_namespace, texture_namespace_paths);
    let bytes = crate::bgsm::write(&bgsm);
    converted_to(out_path, MaterialWrite::Bytes(bytes), format!("[ERROR] Write failed {}", out_path.display()), None)
}

fn write_bgem(
    bgem: &crate::bgem::BgemData,
    out_path: &Path,
    texture_namespace: Option<&str>,
    texture_namespace_paths: &HashSet<String>,
) -> ConvertResult {
    let mut bgem = bgem.clone();
    namespace_bgem_texture_slots(&mut bgem, texture_namespace, texture_namespace_paths);
    let bytes = crate::bgem::write(&bgem);
    converted_to(out_path, MaterialWrite::Bytes(bytes), format!("[ERROR] Write failed {}", out_path.display()), None)
}

fn copy_as_is(src: &Path, out_path: &Path, log_msg: &str) -> ConvertResult {
    converted_to(
        out_path,
        MaterialWrite::Copy(src.to_path_buf()),
        format!("[ERROR] Copy failed {} → {}", src.display(), out_path.display()),
        Some(log_msg.to_owned()),
    )
}

fn converted_to(out_path: &Path, write: MaterialWrite, failure: String, log: Option<String>) -> ConvertResult {
    ConvertResult {
        outcome: MatOutcome::Converted,
        log,
        output: Some(MaterialOutput { path: out_path.to_path_buf(), write, failure }),
        textures: Vec::new(),
    }
}

fn kept_existing(out_path: &Path) -> ConvertResult {
    ConvertResult {
        outcome: MatOutcome::Skipped,
        log: None,
        output: Some(MaterialOutput { path: out_path.to_path_buf(), write: MaterialWrite::Existing, failure: String::new() }),
        textures: Vec::new(),
    }
}

fn write_bytes(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, data)
}

fn copy_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    source_vfs::copy(src, dst).map(|_| ())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvertLogLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct ConvertLog {
    pub level: ConvertLogLevel,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct ConvertProgress {
    pub current: u32,
    pub total: u32,
}

#[derive(Debug, Default, Clone)]
pub struct ConvertMaterialsReport {
    pub assets_written: u32,
    pub warnings: u32,
    pub logs: Vec<ConvertLog>,
    pub progress: Vec<ConvertProgress>,
}

pub fn run_convert_materials(
    mod_path: &Path,
    params: &ConvertMaterialsRequest,
    default_source_game: Game,
    default_target_game: Game,
    source_extracted: &Path,
    target_extracted_dir: Option<&Path>,
    target_data_dir: Option<&Path>,
) -> ConvertMaterialsReport {
    run_convert_materials_with_inventory(
        mod_path,
        params,
        default_source_game,
        default_target_game,
        source_extracted,
        target_extracted_dir,
        target_data_dir,
        None,
    )
}

pub fn run_convert_materials_with_inventory(
    mod_path: &Path,
    params: &ConvertMaterialsRequest,
    default_source_game: Game,
    default_target_game: Game,
    source_extracted: &Path,
    target_extracted_dir: Option<&Path>,
    target_data_dir: Option<&Path>,
    enumerated_source_materials: Option<Vec<MaterialEntry>>,
) -> ConvertMaterialsReport {
    let plan = plan_convert_materials(
        mod_path,
        params,
        default_source_game,
        default_target_game,
        source_extracted,
        target_extracted_dir,
        target_data_dir,
        enumerated_source_materials,
    );
    let convert = |entry: &MaterialEntry| plan.convert(entry).write_loose();
    let results: Vec<ConvertResult> = if plan.entries.len() > 64 {
        plan.entries.par_iter().map(convert).collect()
    } else {
        plan.entries.iter().map(convert).collect()
    };
    report_materials(results)
}

/// Entries are in plan order; [`report_materials`] expects the results in the same order.
pub struct MaterialsPlan<'a> {
    pub entries: Vec<MaterialEntry>,
    request: &'a ConvertMaterialsRequest,
    mod_path: PathBuf,
    source_game: Game,
    target_game: Game,
    cdb_path: Option<PathBuf>,
    target_dirs: Vec<PathBuf>,
}

pub fn plan_convert_materials<'a>(
    mod_path: &Path,
    params: &'a ConvertMaterialsRequest,
    default_source_game: Game,
    default_target_game: Game,
    source_extracted: &Path,
    target_extracted_dir: Option<&Path>,
    target_data_dir: Option<&Path>,
    enumerated_source_materials: Option<Vec<MaterialEntry>>,
) -> MaterialsPlan<'a> {
    let source_game = params.source_game.unwrap_or(default_source_game);
    let target_game = params.target_game.unwrap_or(default_target_game);
    let starfield_to_fo4 = source_game == Game::Starfield && target_game == Game::Fo4;
    let default_cdb = starfield_to_fo4
        .then(|| source_extracted.join("Materials/materialsbeta.cdb"))
        .filter(|path| source_vfs::is_file(&path));
    let cdb_path = params.source_materialsdb.clone().or(default_cdb);

    let mut materials_owned: Vec<MaterialEntry> = if params.convert_all {
        let explicit_output_keys: HashSet<String> = params
            .materials
            .iter()
            .filter(|entry| has_explicit_output_subpath(entry))
            .filter_map(|entry| normalize_material_source_key(&entry.source_path))
            .collect();
        let mut m = enumerated_source_materials
            .unwrap_or_else(|| enumerate_source_materials(source_extracted, starfield_to_fo4));
        if !explicit_output_keys.is_empty() {
            m.retain(|entry| {
                normalize_material_source_key(&entry.source_path)
                    .map(|key| !explicit_output_keys.contains(&key))
                    .unwrap_or(true)
            });
        }
        m.extend(params.materials.iter().cloned());
        m
    } else {
        params.materials.clone()
    };
    // Apply source-path overrides to the full list too: `convert_all` entries never pass through the conversion
    // crate's per-entry override pass, so placeholders would be re-emitted verbatim.
    if !params.source_path_overrides.is_empty() {
        apply_source_path_overrides(
            &mut materials_owned,
            &params.source_path_overrides,
            source_extracted,
        );
    }
    let target_dirs: Vec<PathBuf> = if params.convert_all {
        let mut v = Vec::new();
        if let Some(t) = target_extracted_dir {
            v.push(t.to_path_buf());
        }
        if let Some(t) = target_data_dir {
            v.push(t.to_path_buf());
        }
        v
    } else {
        Vec::new()
    };
    MaterialsPlan {
        entries: materials_owned,
        request: params,
        mod_path: mod_path.to_path_buf(),
        source_game,
        target_game,
        cdb_path,
        target_dirs,
    }
}

impl MaterialsPlan<'_> {
    pub fn cdb_path(&self) -> Option<&Path> {
        self.cdb_path.as_deref()
    }

    pub fn target_dirs(&self) -> &[PathBuf] {
        &self.target_dirs
    }

    pub fn convert(&self, entry: &MaterialEntry) -> ConvertResult {
        let params = self.request;
        convert_one(
            entry,
            &self.mod_path,
            self.source_game,
            self.target_game,
            &params.asset_prefix,
            self.cdb_path.as_deref(),
            params.overwrite_existing,
            &params.bgsm_default_overrides,
            &self.target_dirs,
            &params.target_asset_paths,
            &params.base_overwrite_prefixes,
            &params.base_overwrite_paths,
            params.copy_as_authored,
            params.root_material_relocation.as_ref(),
        )
    }
}

pub fn report_materials(results: Vec<ConvertResult>) -> ConvertMaterialsReport {
    let total = results.len() as u32;
    let mut assets_written: u32 = 0;
    let mut warnings: u32 = 0;
    let mut logs = Vec::new();
    let mut progress = Vec::new();

    for (i, r) in results.iter().enumerate() {
        match &r.outcome {
            MatOutcome::Converted => assets_written += 1,
            MatOutcome::Warning(msg) => {
                warnings += 1;
                let level = if msg.starts_with("[ERROR]") {
                    ConvertLogLevel::Error
                } else {
                    ConvertLogLevel::Warn
                };
                logs.push(ConvertLog {
                    level,
                    message: msg.clone(),
                });
            }
            MatOutcome::Skipped => {}
        }
        if let Some(ref msg) = r.log {
            logs.push(ConvertLog {
                level: ConvertLogLevel::Info,
                message: msg.clone(),
            });
        }
        if i % 10 == 0 || i + 1 == results.len() {
            progress.push(ConvertProgress {
                current: (i + 1) as u32,
                total,
            });
        }
    }

    ConvertMaterialsReport {
        assets_written,
        warnings,
        logs,
        progress,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fo76_swapped_reflectance_and_lighting_maps_trade_back() {
        let mut swapped = crate::bgsm::BgsmData::default();
        swapped.header.signature = crate::bgsm::BGSM_SIGNATURE;
        swapped.header.version = 22;
        swapped.DiffuseTexture = "ATX/Clothes/TacticalOps/ATX_TacticalOps_Gloves_Flag_d.dds\0".into();
        swapped.SpecularTexture = Some("ATX/Clothes/TacticalOps/ATX_TacticalOps_Gloves_Flag_l.dds\0".into());
        swapped.LightingTexture = Some("ATX/Clothes/TacticalOps/ATX_TacticalOps_Gloves_Flag_r.dds\0".into());
        swapped.RootMaterialPath = "\0".into();
        let mut fixed = swapped.clone();
        std::mem::swap(&mut fixed.SpecularTexture, &mut fixed.LightingTexture);

        let bytes = crate::bgsm::write(&swapped);
        assert_eq!(unswap_authored_fo76_reflectance_and_lighting(&bytes, Game::Fo76), Some(crate::bgsm::write(&fixed)));
        assert_eq!(unswap_authored_fo76_reflectance_and_lighting(&crate::bgsm::write(&fixed), Game::Fo76), None);
        assert_eq!(unswap_authored_fo76_reflectance_and_lighting(&bytes, Game::SkyrimSe), None);
    }

    #[test]
    fn authored_bgem_namespaces_selected_textures_and_keeps_every_other_byte() {
        let mut source = crate::bgem::BgemData::default();
        source.header.signature = crate::bgem::BGEM_SIGNATURE;
        source.header.version = 22;
        source.BaseTexture = "Textures\\Effects\\Glow_d.dds\0".into();
        source.NormalTexture = "effects/glow_n.dds\0".into();
        source.EnvmapTexture = "Shared\\Cubemaps\\Mipblur.dds\0".into();
        source.LightingTexture = Some("Effects\\Glow_l.dds\0".into());
        source.GlassEnabled = Some(true);
        source.GlassRoughnessScratch = Some("Effects\\Scratch_d.dds\0".into());
        source.BaseColorScale = 3.5;
        let bytes = crate::bgem::write(&source);
        let selected: HashSet<String> = [
            "textures/effects/glow_d.dds",
            "textures/effects/glow_n.dds",
            "textures/shared/cubemaps/mipblur.dds",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();

        let out = namespace_authored_material_textures(&bytes, Some("FO76"), &selected).unwrap();

        let mut parsed = crate::bgem::parse(&out).unwrap();
        assert_eq!(parsed.BaseTexture, "Textures\\FO76\\Effects\\Glow_d.dds\0");
        assert_eq!(parsed.NormalTexture, "FO76/effects/glow_n.dds\0");
        assert_eq!(parsed.EnvmapTexture, source.EnvmapTexture);
        assert_eq!(parsed.LightingTexture, source.LightingTexture);
        assert_eq!(out.len(), bytes.len() + 2 * "FO76/".len());
        parsed.BaseTexture = source.BaseTexture.clone();
        parsed.NormalTexture = source.NormalTexture.clone();
        assert_eq!(crate::bgem::write(&parsed), bytes);
        assert_eq!(
            authored_material_texture_paths(&out)[..2],
            [
                "Textures\\FO76\\Effects\\Glow_d.dds\0".to_string(),
                "\0".to_string()
            ]
        );
    }

    #[test]
    fn authored_material_without_selected_textures_is_left_alone() {
        let mut source = crate::bgsm::BgsmData::default();
        source.header.signature = crate::bgsm::BGSM_SIGNATURE;
        source.header.version = 20;
        source.DiffuseTexture = "Rocks\\Rock_d.dds\0".into();
        source.RootMaterialPath = "Rocks\\Rock_d.dds\0".into();
        let bytes = crate::bgsm::write(&source);
        let selected: HashSet<String> = ["textures/other/x_d.dds".to_owned()].into();
        assert!(namespace_authored_material_textures(&bytes, Some("FO76"), &selected).is_none());
        assert!(namespace_authored_material_textures(&bytes, None, &HashSet::new()).is_none());

        let rock: HashSet<String> = ["textures/rocks/rock_d.dds".to_owned()].into();
        let out = namespace_authored_material_textures(&bytes, Some("FO76"), &rock).unwrap();
        let parsed = crate::bgsm::parse(&out).unwrap();
        assert_eq!(parsed.DiffuseTexture, "FO76\\Rocks\\Rock_d.dds\0");
        assert_eq!(parsed.RootMaterialPath, source.RootMaterialPath);
    }

    #[test]
    fn fo76_texture_path_rewrites() {
        assert_eq!(
            rename_texture_basename_fo76_to_fo4("Foo_r.dds"),
            Some("Foo_s.dds".to_owned())
        );

        assert_eq!(
            rename_texture_basename_fo76_to_fo4("Bar_l.dds"),
            Some("Bar_g.dds".to_owned())
        );

        assert_eq!(rename_texture_basename_fo76_to_fo4("Baz_d.dds"), None);

        let result = rewrite_texture_path_fo76_to_fo4("Textures/Weapons/Gun_r.dds");
        assert_eq!(result, "Textures/Weapons/Gun_s.dds");

        // FO76 corpse head BGSMs point at `Actors/Customization/Character/Corpse/`, which ships no texture;
        // the real ones live under `Actors/Corpse/`.
        assert_eq!(
            rewrite_texture_path_fo76_to_fo4(
                "Actors/Customization/Character/Corpse/Male/Head_d.dds"
            ),
            "Actors/Corpse/Male/Head_d.dds"
        );
        assert_eq!(
            rewrite_texture_path_fo76_to_fo4(
                "Actors\\Customization\\Character\\Corpse\\Female\\Head_n.dds"
            ),
            "Actors/Corpse/Female/Head_n.dds"
        );

        assert_eq!(
            rewrite_texture_path_fo76_to_fo4(
                "Actors/Customization/Character/GhoulFemale/PlayerGhoul/PlayerGhoulHeadSmoothFemale_d.dds"
            ),
            "Actors/Character/GhoulFemale/PlayerGhoul/PlayerGhoulHeadSmoothFemale_d.dds"
        );
        assert_eq!(
            rewrite_texture_path_fo76_to_fo4(
                "Actors/Customization/Character/GhoulMale/PlayerGhoul/PlayerGhoulHeadSmoothMale_r.dds"
            ),
            "Actors/Character/GhoulMale/PlayerGhoul/PlayerGhoulHeadSmoothMale_s.dds"
        );
        assert_eq!(
            rewrite_texture_path_fo76_to_fo4(
                "Actors/Customization/Character/Piper/PiperHead_l.dds"
            ),
            "Actors/Character/Piper/PiperHead_g.dds"
        );

        assert_eq!(
            rewrite_texture_path_fo76_to_fo4(
                "Actors/Customization/Character/BaseHumanFemale/MidAgeFemaleHead_d.dds"
            ),
            "Actors/Character/MidAgedFemale/MidAgeFemaleHead_d.dds"
        );
        assert_eq!(
            rewrite_texture_path_fo76_to_fo4(
                "Actors/Customization/Character/BaseHumanFemale/OldHumanFemaleHead_n.dds"
            ),
            "Actors/Character/OldHumanFemale/OldHumanFemaleHead_n.dds"
        );
        assert_eq!(
            rewrite_texture_path_fo76_to_fo4(
                "Actors/Customization/Character/BaseHumanMale/OldHumanMaleHead_r.dds"
            ),
            "Actors/Character/OldHumanMale/OldHumanMaleHead_s.dds"
        );
        assert_eq!(
            rewrite_texture_path_fo76_to_fo4(
                "Actors/Customization/Character/BaseHumanMale/Mayor_l.dds"
            ),
            "Actors/Character/Mayor/Mayor_g.dds"
        );

        assert_eq!(
            rewrite_texture_path_fo76_to_fo4("Actors/Corpse/Male/Head_r.dds"),
            "Actors/Corpse/Male/Head_s.dds"
        );
    }

    #[test]
    fn bgsm_downgrade_v20_to_v2_only_for_fo4_target() {
        let bgsm = make_test_bgsm_v20();
        assert_eq!(bgsm.header.version, 20);

        let downgraded = downgrade_bgsm(
            bgsm,
            "Materials/Weapons/TestWeapon.bgsm",
            Game::Fo76,
            Game::Fo4,
        );

        assert_eq!(
            downgraded.header.version, BGSM_VERSION_FO4,
            "version not downgraded"
        );
        assert!(
            downgraded.SpecularTexture.is_none(),
            "SpecularTexture not cleared"
        );
        assert!(
            downgraded.LightingTexture.is_none(),
            "LightingTexture not cleared"
        );
        assert!(downgraded.FlowTexture.is_none(), "FlowTexture not cleared");
        let envmap = downgraded.EnvmapTexture.as_deref().unwrap_or("");
        assert!(!envmap.is_empty(), "cubemap not injected");
        assert_eq!(downgraded.header.env_mapping, Some(true));
        assert_eq!(downgraded.header.env_mapping_mask_scale, Some(1.0));
        assert!(
            !downgraded.RootMaterialPath.is_empty(),
            "RootMaterialPath not synthesised"
        );
        assert!(
            downgraded.WetnessControlEnvMapScale.is_some(),
            "WetnessControlEnvMapScale missing"
        );

        let bgsm = make_test_bgsm_v2();
        let result = downgrade_bgsm(bgsm, "Materials/Test.bgsm", Game::Fo76, Game::Fo4);
        assert_eq!(result.header.version, 2);

        let bgsm = make_test_bgsm_v20();
        let result = downgrade_bgsm(bgsm, "Materials/Test.bgsm", Game::Fo76, Game::Fo76);
        assert_eq!(
            result.header.version, 20,
            "should not downgrade for FO76 target"
        );
    }

    #[test]
    fn bgsm_lighting_emittance_policy_by_path() {
        let mut bgsm = make_test_bgsm_v20();
        bgsm.LightingTexture = Some("Interiors/Industrial/Foo_l.dds".to_owned());
        bgsm.GlowTexture = None;
        bgsm.EmitEnabled = true;
        bgsm.EmittanceColor = Some([1.0, 0.0, 0.0]);
        bgsm.EmittanceMult = 10.0;

        let result = downgrade_bgsm(
            bgsm,
            "Materials/Interiors/Industrial/Foo.bgsm",
            Game::Fo76,
            Game::Fo4,
        );

        assert!(result.GlowTexture.is_none());
        assert!(!result.Glowmap);
        assert!(!result.EmitEnabled);
        assert!(result.EmittanceColor.is_none());
        assert_eq!(result.EmittanceMult, 1.0);

        let mut bgsm = make_test_bgsm_v20();
        bgsm.LightingTexture = Some("Landscape/Plants/Mineral_Ultracite01_l.dds".to_owned());
        bgsm.GlowTexture = None;
        bgsm.EmitEnabled = true;
        bgsm.EmittanceColor = Some([0.8196079, 0.854902, 0.17254902]);
        bgsm.EmittanceMult = 3.0;

        let result = downgrade_bgsm(
            bgsm,
            "Materials/Landscape/Plants/Mineral_Ultracite01.bgsm",
            Game::Fo76,
            Game::Fo4,
        );

        assert_eq!(
            result.GlowTexture.as_deref(),
            Some("Landscape/Plants/Mineral_Ultracite01_g.dds")
        );
        assert!(result.Glowmap);
        assert!(result.EmitEnabled);
        assert_eq!(
            result.EmittanceColor,
            Some([0.8196079, 0.854902, 0.17254902])
        );
        assert_eq!(result.EmittanceMult, 1.0);

        let mut bgsm = make_test_bgsm_v20();
        bgsm.LightingTexture = Some("Landscape/Plants/MineralWall_Ultracite01_l.dds".to_owned());
        bgsm.EmitEnabled = true;
        bgsm.EmittanceColor = Some([0.8196079, 0.854902, 0.17254902]);
        bgsm.EmittanceMult = 3.0;

        let result = downgrade_bgsm(
            bgsm,
            "Materials/Landscape/Plants/MineralWall_Ultracite01.bgsm",
            Game::Fo76,
            Game::Fo4,
        );

        assert!(result.GlowTexture.is_none());
        assert!(!result.Glowmap);
        assert!(!result.EmitEnabled);
        assert!(result.EmittanceColor.is_none());
        assert_eq!(result.EmittanceMult, 1.0);

        let mut bgsm = make_test_bgsm_v20();
        bgsm.LightingTexture = Some("Effects/Foo_l.dds".to_owned());
        bgsm.GlowTexture = None;
        bgsm.EmitEnabled = true;
        bgsm.EmittanceMult = 10.0;

        let result = downgrade_bgsm(bgsm, "Materials/Effects/Foo.bgsm", Game::Fo76, Game::Fo4);

        assert_eq!(result.GlowTexture.as_deref(), Some("Effects/Foo_g.dds"));
        assert!(result.Glowmap);
        assert!(result.EmitEnabled);
        assert_eq!(result.EmittanceMult, 1.0);
    }

    #[test]
    fn a_decal_emits_only_when_its_lighting_mask_has_light() {
        let tmp = tempfile::tempdir().unwrap();
        let material = tmp.path().join("Materials/Decals/Landscape/Dirt.bgsm");
        let lighting = tmp.path().join("textures/Landscape/Ground/Dirt_l.dds");
        std::fs::create_dir_all(lighting.parent().unwrap()).unwrap();
        let emits = |lit_pixels: usize| {
            let mut rgba = [128u8, 200, 255, 0].repeat(16);
            rgba.iter_mut().skip(3).step_by(4).take(lit_pixels).for_each(|alpha| *alpha = 255);
            directxtex_native::write_dds_rgba_image(&lighting, 4, 4, &rgba, "R8G8B8A8_UNORM", false).unwrap();
            let mut bgsm = make_test_bgsm_v20();
            bgsm.LightingTexture = Some("Landscape/Ground/Dirt_l.dds".to_owned());
            bgsm.GlowTexture = None;
            bgsm.EmitEnabled = true;
            bgsm.EmittanceColor = Some([1.0; 3]);
            let source_path = "Materials/Decals/Landscape/Dirt.bgsm";
            drop_unlit_fo76_emission(&mut bgsm, source_path, &material, Game::Fo76, Game::Fo4);
            let converted = downgrade_bgsm(bgsm, source_path, Game::Fo76, Game::Fo4);
            assert_eq!(converted.EmitEnabled, converted.GlowTexture.is_some_and(|glow| !glow.is_empty()));
            converted.EmitEnabled
        };
        assert!(!emits(0));
        assert!(emits(1));
    }

    #[test]
    fn bgsm_named_glow_material_keeps_its_own_emittance_behind_a_glow_map() {
        let mut bgsm = make_test_bgsm_v20();
        bgsm.LightingTexture = Some("Actors/Wendigo/wendigo_glow_l.dds".to_owned());
        bgsm.GlowTexture = None;
        bgsm.EmitEnabled = true;
        bgsm.EmittanceColor = Some([0.627451, 1.0, 0.38431376]);
        bgsm.EmittanceMult = 2.0;

        let result = downgrade_bgsm(
            bgsm,
            "Materials/Actors/Wendigo/WendigoGlow.bgsm",
            Game::Fo76,
            Game::Fo4,
        );

        assert_eq!(
            result.GlowTexture.as_deref(),
            Some("Actors/Wendigo/wendigo_glow_g.dds")
        );
        assert!(result.Glowmap);
        assert!(result.EmitEnabled);
        assert_eq!(result.EmittanceColor, Some([0.627451, 1.0, 0.38431376]));
        assert_eq!(result.EmittanceMult, 1.0);

        let mut bgsm = make_test_bgsm_v20();
        bgsm.LightingTexture = Some("SetDressing/AutoDispenser/AutoDispenserAmmo_l.dds".to_owned());
        bgsm.GlowTexture = None;
        bgsm.Glowmap = false;
        bgsm.EmitEnabled = true;
        bgsm.EmittanceColor = Some([1.0, 0.9568628, 0.43529415]);
        bgsm.EmittanceMult = 10.0;

        let result = downgrade_bgsm(
            bgsm,
            "Materials/SetDressing/AutoDispenser/AutoDispenserAmmo_Glow.bgsm",
            Game::Fo76,
            Game::Fo4,
        );

        assert_eq!(
            result.GlowTexture.as_deref(),
            Some("SetDressing/AutoDispenser/AutoDispenserAmmo_g.dds")
        );
        assert!(result.Glowmap);
        assert!(result.EmitEnabled);
        assert_eq!(result.EmittanceColor, Some([1.0, 0.9568628, 0.43529415]));
        assert_eq!(result.EmittanceMult, 1.0);

        let mut bgsm = make_test_bgsm_v20();
        bgsm.GlowTexture = Some("SetDressing/AutoDispenser/AutoDispenserAmmo_g.dds".to_owned());
        bgsm.Glowmap = false;
        bgsm.EmitEnabled = true;
        bgsm.EmittanceColor = Some([0.925, 0.875, 0.259]);

        let result = downgrade_bgsm(
            bgsm,
            "Materials/SetDressing/AutoDispenser/AutoDispenserAmmo_Glow.bgsm",
            Game::Fo76,
            Game::Fo4,
        );

        assert_eq!(
            result.GlowTexture.as_deref(),
            Some("SetDressing/AutoDispenser/AutoDispenserAmmo_g.dds")
        );
        assert!(result.Glowmap);
        assert!(result.EmitEnabled);
        assert_eq!(result.EmittanceColor, Some([0.925, 0.875, 0.259]));
    }

    #[test]
    fn bgsm_root_template_selection_by_path() {
        let mut bgsm = make_test_bgsm_v20();
        bgsm.Tree = true;
        bgsm.Translucency = Some(true);
        bgsm.TranslucencyTransmissiveScale = Some(1.0);
        bgsm.SpecularTexture = Some("Landscape/Plants/Bramble01_r.dds".to_owned());
        bgsm.LightingTexture = Some("Landscape/Plants/Bramble01_l.dds".to_owned());

        let result = downgrade_bgsm(
            bgsm,
            "Materials/Landscape/Plants/Bramble.BGSM",
            Game::Fo76,
            Game::Fo4,
        );

        assert_eq!(result.RootMaterialPath, "Template/LeafTemplate_Wet.bgsm");
        assert_eq!(result.BackLighting, Some(true));
        assert_eq!(result.BackLightPower, Some(0.25));
        assert_eq!(result.SubsurfaceLighting, Some(true));
        assert_eq!(result.SubsurfaceLightingRolloff, Some(2.0));
        assert_eq!(result.EnvmapTexture.as_deref(), Some(""));
        assert_eq!(result.header.env_mapping, Some(false));
        assert!(result.GlowTexture.is_none());
        assert_eq!(result.SmoothSpecTexture, "Landscape/Plants/Bramble01_s.dds");

        let mut bgsm = make_test_bgsm_v20();
        bgsm.Tree = true;
        bgsm.Translucency = Some(true);

        let result = downgrade_bgsm(
            bgsm,
            "Materials/Landscape/Grass/MtnTop_Grass01.BGSM",
            Game::Fo76,
            Game::Fo4,
        );

        assert_eq!(result.RootMaterialPath, "Template/GrassTemplate_Wet.BGSM");
        assert_eq!(result.SubsurfaceLighting, Some(true));
        assert_eq!(result.EnvmapTexture.as_deref(), Some(""));
        assert_eq!(result.header.env_mapping, Some(false));

        let mut bgsm = make_test_bgsm_v20();
        bgsm.RootMaterialPath = String::new();
        bgsm.Tree = false;

        let result = downgrade_bgsm(
            bgsm,
            "Materials/Landscape/Rocks/RockBoulderForest_SingleDraw01.bgsm",
            Game::Fo76,
            Game::Fo4,
        );

        assert_eq!(result.RootMaterialPath, "template/RockTemplate_Wet.bgsm");
        assert_eq!(result.EnvmapTexture.as_deref(), Some(""));
        assert_eq!(result.header.env_mapping, Some(false));

        let mut bgsm = make_test_bgsm_v20();
        bgsm.RootMaterialPath = String::new();
        bgsm.Tree = false;

        let result = downgrade_bgsm(
            bgsm,
            "Materials/Landscape/Plants/Mineral_Gold01.bgsm",
            Game::Fo76,
            Game::Fo4,
        );

        assert_eq!(result.RootMaterialPath, "template/defaultTemplate_wet.bgsm");
        assert_eq!(result.EnvmapTexture.as_deref(), Some(ORE_GOLD));
        assert_eq!(result.header.env_mapping, Some(true));
        assert_eq!(result.header.env_mapping_mask_scale, Some(1.0));

        let mut bgsm = make_test_bgsm_v20();
        bgsm.RootMaterialPath = "template/defaultTemplate_wet.bgsm".to_owned();

        let result = downgrade_bgsm(
            bgsm,
            "Materials/SetDressing/Carpet/CarpetRunner01.bgsm",
            Game::Fo76,
            Game::Fo4,
        );

        assert_eq!(result.RootMaterialPath, "");
        assert_eq!(result.EnvmapTexture.as_deref(), Some(DEFAULT_DIELECTRIC));
        assert_eq!(result.header.env_mapping, Some(true));
        assert_eq!(result.header.env_mapping_mask_scale, Some(0.3));

        let mut bgsm = make_test_bgsm_v20();
        bgsm.header.decal = true;
        bgsm.header.decal_nofade = true;
        bgsm.RootMaterialPath = String::new();

        let result = downgrade_bgsm(
            bgsm,
            "Materials/SetDressing/NukaWorldProps/SignDecals01.bgsm",
            Game::Fo76,
            Game::Fo4,
        );

        assert_eq!(result.RootMaterialPath, "");
        assert!(result.header.decal);
        assert!(result.header.decal_nofade);
    }

    #[test]
    fn select_cubemap_by_material_path() {
        let cases = [
            ("Materials/Props/Ore/ore_gold.bgsm", ORE_GOLD),
            ("Materials/Props/Ore/ore_silver.bgsm", ORE_SILVER),
            ("Materials/Props/Ore/ore_copper.bgsm", CUBEMAP_COPPER),
            ("Materials/Props/Ore/ore_iron.bgsm", ORE_IRON),
            ("Materials/Props/Ore/ore_blacktitanium.bgsm", ORE_OBSIDIAN),
            ("Materials/Props/Ore/ore_coal.bgsm", ORE_OBSIDIAN),
            ("Materials/Props/Ore/ore_ultracite01_new.bgsm", ORE_STEEL),
            ("Materials/Props/Ore/ore_uranium.bgsm", ORE_STEEL),
            ("Materials/Props/IngotAndOre/titaniumore.bgsm", ORE_STEEL),
            (
                "Materials/Landscape/Minerals/mineral_hp_copper01.bgsm",
                CUBEMAP_COPPER,
            ),
            ("Materials/Landscape/Plants/mineral_gold01.bgsm", ORE_GOLD),
            (
                "Materials/Landscape/Plants/irradiatedore_01.bgsm",
                ORE_STEEL,
            ),
        ];

        for (path, expected) in cases {
            assert_eq!(
                select_cubemap(path),
                Some((expected, 1.0)),
                "unexpected cubemap for {path}"
            );
        }

        // "score"/"forest" contain the substring "ore" but are not ore: they must get no cubemap.
        assert_eq!(
            select_cubemap("Materials/Furniture/Ally/score_s13_signjoeybello.bgsm"),
            None
        );
        assert_eq!(
            select_cubemap("Materials/Landscape/Ground/forestfloor01.bgsm"),
            None
        );

        for path in [
            "Materials/Landscape/Rocks/RockCliff76.bgsm",
            "Materials/SetDressing/Toys/TeddyBear01.bgsm",
            "Materials/Props/PlasticFruitBowl.bgsm",
            "Materials/SetDressing/CeramicTurkey.bgsm",
            "Materials/Architecture/Unique/BridgeConcrete01Details.bgsm",
            "Materials/Furniture/WoodChair01.bgsm",
        ] {
            assert_eq!(select_cubemap(path), None, "expected no cubemap for {path}");
        }

        assert_eq!(
            select_cubemap("Materials/SetDressing/BronzeStatue01.bgsm"),
            Some((OUT_BRONZE, 0.5))
        );
        assert_eq!(
            select_cubemap("Materials/SetDressing/CopperPipe01.bgsm"),
            Some((OUT_COPPER, 0.5))
        );
        assert_eq!(
            select_cubemap("Materials/SetDressing/ChromeBumper01.bgsm"),
            Some((METAL_CHROME, 0.5))
        );

        for path in [
            "Materials/Landscape/Roads/RoadRailings01.bgsm",
            "Materials/Vehicles/FlatbedTrailerSmall/FlatbedTrailerSmall01.bgsm",
            "Materials/SetDressing/MetalBarrelRust01.bgsm",
        ] {
            assert_eq!(
                select_cubemap(path),
                Some((DEFAULT_OUTSIDE, 0.3)),
                "expected subtle metal reflection for {path}"
            );
        }

        assert_eq!(
            select_cubemap("Materials/Architecture/Iron_Mountain/StoneWallDirty01.bgsm"),
            None
        );

        assert_eq!(
            select_cubemap("Materials/Weapons/10mm/Receiver.bgsm"),
            Some((DEFAULT_OUTSIDE, 1.0))
        );

        assert_eq!(
            select_cubemap_bgem("Materials/SetDressing/Glass/WindowGlass01.bgem"),
            Some((DEFAULT_OUTSIDE, 1.0))
        );
        assert_eq!(select_cubemap_bgem("Materials/Effects/Smoke01.bgem"), None);
    }

    #[test]
    fn json_materials_convert_to_binary_v2() {
        let data = br##"{
            "bCastShadows": true,
            "bPBR": true,
            "cSpecularColor": "#ffffff",
            "fSmoothness": 1.0,
            "sDiffuseTexture": "ATX\\SetDressing\\Foo\\Foo_d.dds",
            "sNormalTexture": "ATX\\SetDressing\\Foo\\Foo_n.dds",
            "sSpecularTexture": "ATX\\SetDressing\\Foo\\Foo_r.dds",
            "sLightingTexture": "ATX\\SetDressing\\Foo\\Foo_l.dds"
        }"##;
        let bgsm = parse_json_bgsm(data).expect("json bgsm");
        let downgraded = downgrade_bgsm(
            bgsm,
            "Materials/ATX/SetDressing/Foo/Foo.bgsm",
            Game::Fo76,
            Game::Fo4,
        );
        let bytes = crate::bgsm::write(&downgraded);

        assert_eq!(&bytes[..4], b"BGSM");
        assert_eq!(downgraded.header.version, BGSM_VERSION_FO4);
        assert_eq!(downgraded.DiffuseTexture, "ATX/SetDressing/Foo/Foo_d.dds");
        assert_eq!(downgraded.NormalTexture, "ATX/SetDressing/Foo/Foo_n.dds");
        assert_eq!(
            downgraded.SmoothSpecTexture,
            "ATX/SetDressing/Foo/Foo_s.dds"
        );

        let data = br##"{
            "bZBufferWrite": false,
            "cBaseColor": "#ffffff",
            "fBaseColorScale": 1.0,
            "sBaseTexture": "Effects\\ColorBlackZeroAlphaUtility.dds",
            "sEnvmapMaskTexture": "",
            "sEnvmapTexture": "",
            "sGreyscaleTexture": "",
            "sNormalTexture": ""
        }"##;
        let bgem = parse_json_bgem(data).expect("json bgem");
        let downgraded = downgrade_bgem(
            bgem,
            "Materials/Interface/HUDGlassFlat.bgem",
            Game::Fo76,
            Game::Fo4,
        );
        let bytes = crate::bgem::write(&downgraded);

        assert_eq!(&bytes[..4], b"BGEM");
        assert_eq!(downgraded.header.version, BGEM_VERSION_FO4);
        assert_eq!(
            downgraded.BaseTexture,
            "Effects/ColorBlackZeroAlphaUtility.dds"
        );
    }

    #[test]
    fn glass_keeps_its_reflections_in_the_fo4_version() {
        let written = |mapping: bool| {
            let mut glass = parse_json_bgem(br#"{ "sBaseTexture": "Props/Glass_d.dds", "sEnvmapTexture": "Shared/Cubemaps/EyeCubeMap.dds" }"#).unwrap();
            glass.EnvironmentMapping = Some(mapping);
            glass.EnvironmentMappingMaskScale = Some(1.97);
            let glass = downgrade_bgem(glass, "Materials/Props/Glass.bgem", Game::Fo76, Game::Fo4);
            crate::bgem::parse(&crate::bgem::write(&glass)).unwrap().header
        };
        assert_eq!((written(true).env_mapping, written(true).env_mapping_mask_scale), (Some(true), Some(1.97)));
        assert_eq!(written(false).env_mapping, Some(false));
    }

    #[test]
    fn source_material_enumeration_walks_tree_or_uses_inventory() {
        let tmp = std::env::temp_dir().join("enumerate_source_materials_walks");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("Materials").join("Sub")).unwrap();
        fs::write(tmp.join("Materials").join("a.bgsm"), b"x").unwrap();
        fs::write(tmp.join("Materials").join("Sub").join("b.bgem"), b"x").unwrap();
        fs::write(tmp.join("Materials").join("Sub").join("c.txt"), b"x").unwrap();

        let entries = enumerate_source_materials(&tmp, false);

        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|e| e.source_path.ends_with("a.bgsm")));
        assert!(
            entries
                .iter()
                .any(|e| e.source_path == "Materials/Sub/b.bgem")
        );
        let _ = fs::remove_dir_all(&tmp);

        let temp = std::env::temp_dir().join("pre_enumerated_source_materials");
        let _ = fs::remove_dir_all(&temp);
        let source = temp.join("source");
        fs::create_dir_all(source.join("Materials/Nested")).unwrap();
        fs::write(
            source.join("Materials/Nested/not-a-material.bgsm"),
            b"invalid",
        )
        .unwrap();
        let request = ConvertMaterialsRequest::from_json(&serde_json::json!({
            "materials": [],
            "convert_all": true,
            "overwrite_existing": true,
        }))
        .unwrap();

        let report = run_convert_materials_with_inventory(
            &temp.join("mod"),
            &request,
            Game::Fo76,
            Game::Fo4,
            &source,
            None,
            None,
            Some(Vec::new()),
        );

        assert_eq!(report.assets_written, 0);
        assert_eq!(report.warnings, 0);
        assert!(report.logs.is_empty());
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn stale_existing_fo76_bgsm_outputs_are_regenerated() {
        let tmp = std::env::temp_dir().join(format!(
            "existing_static_fo76_bgsm_with_emit_enabled_is_stale_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("stale.bgsm");

        let mut bgsm = make_test_bgsm_v2();
        bgsm.EmitEnabled = true;
        std::fs::write(&path, crate::bgsm::write(&bgsm)).unwrap();

        assert!(
            !existing_output_matches_signature(
                &path,
                "Materials/Props/Test.bgsm",
                Game::Fo76,
                Game::Fo4
            ),
            "static FO76-derived v2 BGSMs with EmitEnabled must be regenerated"
        );
        assert!(
            existing_output_matches_signature(
                &path,
                "Materials/Effects/Test.bgsm",
                Game::Fo76,
                Game::Fo4
            ),
            "effect materials keep their emissive behavior"
        );
        assert!(
            existing_output_matches_signature(
                &path,
                "Materials/Props/Test.bgsm",
                Game::Fo4,
                Game::Fo4
            ),
            "non-FO76 source materials are not part of this repair policy"
        );

        bgsm.EmitEnabled = false;
        std::fs::write(&path, crate::bgsm::write(&bgsm)).unwrap();
        assert!(
            existing_output_matches_signature(
                &path,
                "Materials/Props/Test.bgsm",
                Game::Fo76,
                Game::Fo4
            ),
            "after regeneration the output can be skipped normally"
        );

        bgsm.EmitEnabled = true;
        bgsm.Glowmap = true;
        bgsm.EmittanceColor = Some([0.8196079, 0.854902, 0.17254902]);
        bgsm.GlowTexture = Some("Landscape/Plants/Mineral_Ultracite01_g.dds".to_owned());
        std::fs::write(&path, crate::bgsm::write(&bgsm)).unwrap();
        assert!(existing_output_matches_signature(
            &path,
            "Materials/Landscape/Plants/Mineral_Ultracite01.bgsm",
            Game::Fo76,
            Game::Fo4
        ));

        bgsm.GlowTexture = None;
        std::fs::write(&path, crate::bgsm::write(&bgsm)).unwrap();
        assert!(
            !existing_output_matches_signature(
                &path,
                "Materials/Landscape/Plants/Mineral_Ultracite01.bgsm",
                Game::Fo76,
                Game::Fo4
            ),
            "ultracite output without its glow binding must be regenerated"
        );
        let _ = std::fs::remove_dir_all(&tmp);

        let tmp = std::env::temp_dir().join(format!(
            "existing_named_glow_fo76_bgsm_without_emittance_is_stale_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("stale.bgsm");
        let source_path = "Materials/SetDressing/AutoDispenser/AutoDispenserAmmo_Glow.bgsm";

        let mut bgsm = make_test_bgsm_v2();
        bgsm.EmitEnabled = false;
        bgsm.Glowmap = true;
        bgsm.GlowTexture = Some("SetDressing/AutoDispenser/AutoDispenserAmmo_g.dds".to_owned());
        std::fs::write(&path, crate::bgsm::write(&bgsm)).unwrap();
        assert!(!existing_output_matches_signature(
            &path,
            source_path,
            Game::Fo76,
            Game::Fo4
        ));

        bgsm.EmitEnabled = true;
        bgsm.EmittanceColor = Some([1.0, 1.0, 1.0]);
        std::fs::write(&path, crate::bgsm::write(&bgsm)).unwrap();
        assert!(existing_output_matches_signature(
            &path,
            source_path,
            Game::Fo76,
            Game::Fo4
        ));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn base_overwrite_prefixes_let_a_colliding_material_through() {
        let tmp = std::env::temp_dir().join("materials_base_overwrite_prefix");
        let source = tmp.join("source");
        let out = tmp.join("mod");
        let target = tmp.join("target");
        let _ = std::fs::remove_dir_all(&tmp);

        for kit in ["handmade", "handmade_hotrod"] {
            let src_kit = source.join("Materials").join("Weapons").join(kit);
            let tgt_kit = target.join("Materials").join("Weapons").join(kit);
            std::fs::create_dir_all(&src_kit).unwrap();
            std::fs::create_dir_all(&tgt_kit).unwrap();
            let mat = make_test_bgsm(20);
            std::fs::write(src_kit.join("piperifle.bgsm"), crate::bgsm::write(&mat)).unwrap();
            std::fs::write(tgt_kit.join("piperifle.bgsm"), b"fo4-base").unwrap();
        }

        let output_for = |kit: &str| {
            out.join("data")
                .join("Materials")
                .join("Weapons")
                .join(kit)
                .join("piperifle.bgsm")
        };
        let request = |prefixes: Vec<String>| ConvertMaterialsRequest {
            materials: vec![],
            source_game: Some(Game::Fo76),
            target_game: Some(Game::Fo4),
            asset_prefix: String::new(),
            source_materialsdb: None,
            overwrite_existing: true,
            bgsm_default_overrides: vec![],
            convert_all: true,
            pbr_carry: false,
            source_path_overrides: HashMap::new(),
            target_asset_paths: HashSet::new(),
            base_overwrite_prefixes: prefixes,
            base_overwrite_paths: HashSet::new(),
            copy_as_authored: false,
            root_material_relocation: None,
        };

        run_convert_materials(
            &out,
            &request(Vec::new()),
            Game::Fo76,
            Game::Fo4,
            &source,
            Some(&target),
            None,
        );
        assert!(
            !output_for("handmade").is_file(),
            "colliding material must be skipped without an allowlist"
        );

        run_convert_materials(
            &out,
            &request(vec![normalize_base_overwrite_prefix(
                "materials/weapons/handmade/",
            )]),
            Game::Fo76,
            Game::Fo4,
            &source,
            Some(&target),
            None,
        );
        assert!(
            output_for("handmade").is_file(),
            "allowlisted material must overwrite the base-owned path"
        );
        assert!(
            !output_for("handmade_hotrod").is_file(),
            "sibling kit must not be swept in by the prefix"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn convert_all_applies_source_path_override_to_enumerated_entry() {
        // `convert_all` enumerates the source tree itself; those entries must still honor the source-path override,
        // or NIFs keep the placeholder.
        let tmp = std::env::temp_dir().join("convert_all_source_path_override");
        let source = tmp.join("source");
        let out = tmp.join("mod");
        let ground = source.join("Materials").join("Landscape").join("Ground");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&ground).unwrap();

        let mut temp = make_test_bgsm(20);
        temp.DiffuseTexture = "Landscape/Ground/TEMP_GroundTexture01_d.dds".to_string();
        temp.NormalTexture = "Landscape/Ground/TEMP_GroundTexture01_n.dds".to_string();
        std::fs::write(
            ground.join("temp_groundtexture01.bgsm"),
            crate::bgsm::write(&temp),
        )
        .unwrap();

        let mut forest = make_test_bgsm(20);
        forest.DiffuseTexture = "Landscape/Ground/ForestRocks01_d.dds".to_string();
        forest.NormalTexture = "Landscape/Ground/ForestRocks01_n.dds".to_string();
        std::fs::write(
            ground.join("forestrocks01.bgsm"),
            crate::bgsm::write(&forest),
        )
        .unwrap();

        let mut overrides = HashMap::new();
        overrides.insert(
            "materials/landscape/ground/temp_groundtexture01.bgsm".to_string(),
            "materials/landscape/ground/forestrocks01.bgsm".to_string(),
        );

        let request = ConvertMaterialsRequest {
            materials: vec![],
            source_game: Some(Game::Fo76),
            target_game: Some(Game::Fo4),
            asset_prefix: String::new(),
            source_materialsdb: None,
            overwrite_existing: false,
            bgsm_default_overrides: vec![],
            convert_all: true,
            pbr_carry: false,
            source_path_overrides: overrides,
            target_asset_paths: HashSet::new(),
            base_overwrite_prefixes: Vec::new(),
            base_overwrite_paths: HashSet::new(),
            copy_as_authored: false,
            root_material_relocation: None,
        };

        run_convert_materials(&out, &request, Game::Fo76, Game::Fo4, &source, None, None);

        let written = out
            .join("data")
            .join("Materials")
            .join("Landscape")
            .join("Ground")
            .join("temp_groundtexture01.bgsm");
        assert!(
            written.is_file(),
            "expected output at {}",
            written.display()
        );
        let parsed = crate::bgsm::parse(&source_vfs::read(&written).unwrap()).unwrap();
        assert!(
            parsed
                .DiffuseTexture
                .to_lowercase()
                .contains("forestrocks01"),
            "convert_all TEMP material must convert from the override source \
             (forestrocks01), got diffuse {}",
            parsed.DiffuseTexture
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn copy_as_authored_converts_an_fo4_era_leftover_instead_of_copying_it() {
        let tmp = std::env::temp_dir().join(format!("legacy_leftover_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let source = tmp.join("source");
        let out = tmp.join("mod");
        let suits = source.join("Materials").join("Clothes");
        std::fs::create_dir_all(&suits).unwrap();
        let mut suit = make_test_bgsm(22);
        suit.DiffuseTexture = "Clothes/Suit_d.dds".to_string();
        suit.SmoothSpecTexture = "Clothes/Suit_s.dds".to_string();
        let source_bytes = crate::bgsm::write(&suit);
        let source_file = suits.join("suit.bgsm");
        std::fs::write(&source_file, &source_bytes).unwrap();
        let request = ConvertMaterialsRequest {
            materials: vec![MaterialEntry {
                source_path: "Materials/Clothes/suit.bgsm".to_string(),
                resolved_path: source_file.to_string_lossy().into_owned(),
                is_cdb_ref: false,
                output_subpath: None,
                texture_namespace: None,
                texture_namespace_paths: HashSet::new(),
            }],
            source_game: Some(Game::Fo76),
            target_game: Some(Game::Fo4),
            asset_prefix: String::new(),
            source_materialsdb: None,
            overwrite_existing: false,
            bgsm_default_overrides: Vec::new(),
            convert_all: false,
            pbr_carry: false,
            source_path_overrides: HashMap::new(),
            target_asset_paths: HashSet::new(),
            base_overwrite_prefixes: Vec::new(),
            base_overwrite_paths: HashSet::new(),
            copy_as_authored: true,
            root_material_relocation: None,
        };

        let report =
            run_convert_materials(&out, &request, Game::Fo76, Game::Fo4, &source, None, None);

        assert_eq!(report.assets_written, 1);
        let written = source_vfs::read(out.join("data/Materials/Clothes/suit.bgsm")).unwrap();
        assert_ne!(written, source_bytes);
        let converted = crate::bgsm::parse(&written).unwrap();
        assert_eq!(converted.header.version, BGSM_VERSION_FO4);
        assert!(crate::bgsm::has_legacy_smoothspec(&converted));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_see_through_material_copied_as_authored_never_occludes() {
        let marked = |bytes: &[u8]| mark_authored_see_through(bytes.to_vec(), Game::Fo76, Game::Fo4);
        for version in [2, 20, 22] {
            let mut bgsm = make_test_bgsm(version);
            bgsm.header.alpha_test = false;
            bgsm.header.alpha_blend_mode0 = 0;
            bgsm.header.non_occluder = false;
            let solid = crate::bgsm::write(&bgsm);
            assert_eq!(marked(&solid), solid, "v{version}: a solid surface keeps every byte");
            bgsm.header.alpha_test = true;
            let cutout = crate::bgsm::write(&bgsm);
            bgsm.header.non_occluder = true;
            assert_eq!(marked(&cutout), crate::bgsm::write(&bgsm), "v{version}: only the flag changes");
        }
        let mut bgem = crate::bgem::BgemData::default();
        bgem.header.signature = crate::bgem::BGEM_SIGNATURE;
        bgem.header.version = 22;
        bgem.header.alpha_blend_mode0 = 1;
        let blended = crate::bgem::write(&bgem);
        bgem.header.non_occluder = true;
        assert_eq!(marked(&blended), crate::bgem::write(&bgem));
    }

    #[test]
    fn copy_as_authored_writes_source_bytes_to_the_usual_output_path() {
        let tmp = std::env::temp_dir().join(format!("copy_as_authored_{}", std::process::id()));
        let source = tmp.join("source");
        let out = tmp.join("mod");
        let rocks = source.join("Materials").join("Rocks");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&rocks).unwrap();
        let mut rock = make_test_bgsm(22);
        rock.DiffuseTexture = "Rocks/Rock01_d.dds".to_string();
        let source_bytes = crate::bgsm::write(&rock);
        let source_file = rocks.join("rock01.bgsm");
        std::fs::write(&source_file, &source_bytes).unwrap();
        let written = out
            .join("data")
            .join("Materials")
            .join("FO76")
            .join("Rocks")
            .join("rock01.bgsm");
        std::fs::create_dir_all(written.parent().unwrap()).unwrap();
        std::fs::write(&written, crate::bgsm::write(&make_test_bgsm(2))).unwrap();

        let mut request = ConvertMaterialsRequest {
            materials: vec![MaterialEntry {
                source_path: "Materials/Rocks/rock01.bgsm".to_string(),
                resolved_path: source_file.to_string_lossy().into_owned(),
                is_cdb_ref: false,
                output_subpath: Some("Materials/FO76/Rocks/rock01.bgsm".to_string()),
                texture_namespace: None,
                texture_namespace_paths: HashSet::new(),
            }],
            source_game: Some(Game::Fo76),
            target_game: Some(Game::Fo4),
            asset_prefix: String::new(),
            source_materialsdb: None,
            overwrite_existing: false,
            bgsm_default_overrides: vec![("bCastShadows".to_string(), serde_json::json!(true))],
            convert_all: false,
            pbr_carry: false,
            source_path_overrides: HashMap::new(),
            target_asset_paths: HashSet::new(),
            base_overwrite_prefixes: Vec::new(),
            base_overwrite_paths: HashSet::new(),
            copy_as_authored: true,
            root_material_relocation: None,
        };
        let report =
            run_convert_materials(&out, &request, Game::Fo76, Game::Fo4, &source, None, None);

        assert_eq!(report.assets_written, 1);
        assert_eq!(std::fs::read(&written).unwrap(), source_bytes);

        request.overwrite_existing = true;
        let report =
            run_convert_materials(&out, &request, Game::Fo76, Game::Fo4, &source, None, None);
        assert_eq!(report.assets_written, 0);
        assert_eq!(report.warnings, 0);

        rock.DiffuseTexture = "Rocks/Rock02_d.dds".to_string();
        let changed_bytes = crate::bgsm::write(&rock);
        std::fs::write(&source_file, &changed_bytes).unwrap();
        let report =
            run_convert_materials(&out, &request, Game::Fo76, Game::Fo4, &source, None, None);
        assert_eq!(report.assets_written, 1);
        assert_eq!(std::fs::read(&written).unwrap(), changed_bytes);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn template_relocation() -> RootMaterialRelocation {
        RootMaterialRelocation {
            namespace: "FO76".to_string(),
            relocated: ["template/basicrough.bgsm", "template/woodtemplate_wet.bgsm"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    fn v22_bgsm_rooted_on(root: &str) -> crate::bgsm::BgsmData {
        let mut material = make_test_bgsm(22);
        material.DiffuseTexture = "Architecture/Whitespring/Awning_d.dds\0".to_string();
        material.RootMaterialPath = root.to_string();
        material
    }

    #[test]
    fn a_material_copied_as_authored_roots_on_the_relocated_template() {
        let tmp =
            std::env::temp_dir().join(format!("native_copy_relocated_root_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let source = tmp.join("source");
        let out = tmp.join("out");
        let dir = source.join("Materials").join("Architecture");
        std::fs::create_dir_all(&dir).unwrap();
        let source_file = dir.join("awning01.bgsm");
        std::fs::write(
            &source_file,
            crate::bgsm::write(&v22_bgsm_rooted_on("Template/basicrough.bgsm\0")),
        )
        .unwrap();

        let request = ConvertMaterialsRequest {
            materials: vec![MaterialEntry {
                source_path: "Materials/Architecture/awning01.bgsm".to_string(),
                resolved_path: source_file.to_string_lossy().into_owned(),
                is_cdb_ref: false,
                output_subpath: None,
                texture_namespace: None,
                texture_namespace_paths: HashSet::new(),
            }],
            source_game: Some(Game::Fo76),
            target_game: Some(Game::Fo4),
            asset_prefix: String::new(),
            source_materialsdb: None,
            overwrite_existing: true,
            bgsm_default_overrides: vec![],
            convert_all: false,
            pbr_carry: false,
            source_path_overrides: HashMap::new(),
            target_asset_paths: HashSet::new(),
            base_overwrite_prefixes: Vec::new(),
            base_overwrite_paths: HashSet::new(),
            copy_as_authored: true,
            root_material_relocation: Some(template_relocation()),
        };
        run_convert_materials(&out, &request, Game::Fo76, Game::Fo4, &source, None, None);

        let written = out
            .join("data")
            .join("Materials")
            .join("Architecture")
            .join("awning01.bgsm");
        let parsed = crate::bgsm::parse(&source_vfs::read(&written).unwrap()).unwrap();
        assert_eq!(parsed.RootMaterialPath, "FO76/Template/basicrough.bgsm\0");
        let report =
            run_convert_materials(&out, &request, Game::Fo76, Game::Fo4, &source, None, None);
        assert_eq!(report.assets_written, 0);
        assert_eq!(report.warnings, 0);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn convert_all_drops_default_output_when_explicit_subpath_is_queued() {
        let tmp = std::env::temp_dir().join(format!(
            "convert_all_explicit_output_subpath_{}",
            std::process::id()
        ));
        let source = tmp.join("source");
        let out = tmp.join("mod");
        let grass = source.join("Materials").join("Landscape").join("Grass");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&grass).unwrap();

        let mut hemlock = make_test_bgsm(20);
        hemlock.DiffuseTexture = "Landscape/Grass/Forest76WaterHemlock01_D.dds".to_string();
        hemlock.NormalTexture = "Landscape/Grass/Forest76WaterHemlock01_n.dds".to_string();
        std::fs::write(
            grass.join("forest76waterhemlock01.bgsm"),
            crate::bgsm::write(&hemlock),
        )
        .unwrap();

        let request = ConvertMaterialsRequest {
            materials: vec![MaterialEntry {
                source_path: "Materials/Landscape/Grass/forest76waterhemlock01.bgsm".to_string(),
                resolved_path: grass
                    .join("forest76waterhemlock01.bgsm")
                    .to_string_lossy()
                    .to_string(),
                is_cdb_ref: false,
                output_subpath: Some(
                    "Materials/FO76/Landscape/Grass/forest76waterhemlock01.bgsm".to_string(),
                ),
                texture_namespace: Some("FO76".to_string()),
                texture_namespace_paths: HashSet::new(),
            }],
            source_game: Some(Game::Fo76),
            target_game: Some(Game::Fo4),
            asset_prefix: String::new(),
            source_materialsdb: None,
            overwrite_existing: true,
            bgsm_default_overrides: vec![],
            convert_all: true,
            pbr_carry: false,
            source_path_overrides: HashMap::new(),
            target_asset_paths: HashSet::new(),
            base_overwrite_prefixes: Vec::new(),
            base_overwrite_paths: HashSet::new(),
            copy_as_authored: false,
            root_material_relocation: None,
        };

        run_convert_materials(&out, &request, Game::Fo76, Game::Fo4, &source, None, None);

        let root_output = out
            .join("data")
            .join("Materials")
            .join("Landscape")
            .join("Grass")
            .join("forest76waterhemlock01.bgsm");
        let namespaced_output = out
            .join("data")
            .join("Materials")
            .join("FO76")
            .join("Landscape")
            .join("Grass")
            .join("forest76waterhemlock01.bgsm");
        assert!(
            !root_output.exists(),
            "default output should be suppressed when explicit output_subpath is queued"
        );
        assert!(
            namespaced_output.is_file(),
            "expected namespaced output at {}",
            namespaced_output.display()
        );
        let parsed = crate::bgsm::parse(&source_vfs::read(&namespaced_output).unwrap()).unwrap();
        assert_eq!(
            parsed.DiffuseTexture.trim_end_matches('\0'),
            "FO76/Landscape/Grass/Forest76WaterHemlock01_D.dds"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bgsm_missing_smoothspec_uses_existing_fo76_specular_bundle() {
        let tmp = std::env::temp_dir().join(format!(
            "bgsm_missing_smoothspec_uses_existing_fo76_specular_bundle_{}",
            std::process::id()
        ));
        let source = tmp.join("source");
        let out = tmp.join("mod");
        let material_dir = source
            .join("Materials")
            .join("SetDressing")
            .join("PlayerHouse_Ruin");
        let texture_dir = source
            .join("textures")
            .join("SetDressing")
            .join("PlayerHouse_Ruin");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&material_dir).unwrap();
        std::fs::create_dir_all(&texture_dir).unwrap();
        std::fs::write(
            texture_dir.join("playerhouse_ruin_kitchenrefrigerator01_r.DDS"),
            b"r",
        )
        .unwrap();
        std::fs::write(
            texture_dir.join("playerhouse_ruin_kitchenrefrigerator01_l.DDS"),
            b"l",
        )
        .unwrap();

        let mut material = make_test_bgsm(20);
        material.DiffuseTexture =
            "SetDressing/PlayerHouse_Ruin/playerhouse_ruin_kitchenrefrigerator05_d.dds".to_string();
        material.NormalTexture =
            "SetDressing/PlayerHouse_Ruin/playerhouse_ruin_kitchenrefrigerator05_n.dds".to_string();
        material.SmoothSpecTexture =
            "SetDressing/PlayerHouse_Ruin/playerhouse_ruin_kitchenrefrigerator05_s.dds".to_string();
        material.SpecularTexture = Some(
            "SetDressing/PlayerHouse_Ruin/playerhouse_ruin_kitchenrefrigerator01_r.DDS".to_string(),
        );
        material.LightingTexture = Some(
            "SetDressing/PlayerHouse_Ruin/playerhouse_ruin_kitchenrefrigerator01_l.DDS".to_string(),
        );
        let source_material = material_dir.join("PlayerHouse_Ruin_KitchenRefrigerator05.BGSM");
        std::fs::write(&source_material, crate::bgsm::write(&material)).unwrap();

        let request = ConvertMaterialsRequest {
            materials: vec![MaterialEntry {
                source_path:
                    "Materials/SetDressing/PlayerHouse_Ruin/PlayerHouse_Ruin_KitchenRefrigerator05.BGSM"
                        .to_string(),
                resolved_path: source_material.to_string_lossy().to_string(),
                is_cdb_ref: false,
                output_subpath: Some(
                    "Materials/FO76/SetDressing/PlayerHouse_Ruin/PlayerHouse_Ruin_KitchenRefrigerator05.BGSM"
                        .to_string(),
                ),
                texture_namespace: Some("FO76".to_string()),
                texture_namespace_paths: HashSet::new(),
            }],
            source_game: Some(Game::Fo76),
            target_game: Some(Game::Fo4),
            asset_prefix: String::new(),
            source_materialsdb: None,
            overwrite_existing: true,
            bgsm_default_overrides: vec![],
            convert_all: false,
            pbr_carry: false,
            source_path_overrides: HashMap::new(),
            target_asset_paths: HashSet::new(),
            base_overwrite_prefixes: Vec::new(),
            base_overwrite_paths: HashSet::new(),
            copy_as_authored: false,
            root_material_relocation: None,
        };

        run_convert_materials(&out, &request, Game::Fo76, Game::Fo4, &source, None, None);

        let output = out
            .join("data")
            .join("Materials")
            .join("FO76")
            .join("SetDressing")
            .join("PlayerHouse_Ruin")
            .join("PlayerHouse_Ruin_KitchenRefrigerator05.BGSM");
        let parsed = crate::bgsm::parse(&source_vfs::read(&output).unwrap()).unwrap();
        assert_eq!(
            parsed
                .SmoothSpecTexture
                .trim_end_matches('\0')
                .to_ascii_lowercase(),
            "fo76/setdressing/playerhouse_ruin/playerhouse_ruin_kitchenrefrigerator01_s.dds"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn starfield_mat_failure_does_not_copy_unreadable_material_to_fo4() {
        let root =
            std::env::temp_dir().join(format!("b21_sf_material_failure_{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let source = root.join("outfit.mat");
        fs::write(&source, b"{\"Objects\":[]}").unwrap();
        let request = ConvertMaterialsRequest::from_json(&serde_json::json!({
            "source_game": "starfield", "target_game": "fo4", "overwrite_existing": true,
            "materials": [{"source_path": "Materials/Clothes/outfit.mat", "resolved_path": source}],
        }))
        .unwrap();
        let report = run_convert_materials(
            &root.join("mod"),
            &request,
            Game::Starfield,
            Game::Fo4,
            &root,
            None,
            None,
        );
        assert_eq!(report.assets_written, 0);
        assert_eq!(report.warnings, 1);
        assert!(!root.join("mod/data/Materials/Clothes/outfit.mat").exists());
        assert!(!root.join("mod/data/Materials/Clothes/outfit.bgsm").exists());
    }

    fn make_test_bgsm_v20() -> crate::bgsm::BgsmData {
        make_test_bgsm(20)
    }

    fn make_test_bgsm_v2() -> crate::bgsm::BgsmData {
        make_test_bgsm(2)
    }

    fn make_test_bgsm(version: u32) -> crate::bgsm::BgsmData {
        use crate::base::BaseHeader;
        crate::bgsm::BgsmData {
            header: BaseHeader {
                signature: 0x4D534742,
                version,
                tile_u: false,
                tile_v: false,
                u_offset: 0.0,
                v_offset: 0.0,
                u_scale: 1.0,
                v_scale: 1.0,
                alpha: 1.0,
                alpha_blend_mode0: 0,
                alpha_blend_mode1: 6,
                alpha_blend_mode2: 7,
                alpha_test_ref: 128,
                alpha_test: false,
                zbuffer_write: true,
                zbuffer_test: true,
                ssr: false,
                wet_ssr: false,
                decal: false,
                two_sided: false,
                decal_nofade: false,
                non_occluder: false,
                refraction: false,
                refraction_falloff: false,
                refraction_power: 0.0,
                env_mapping: None,
                env_mapping_mask_scale: None,
                depth_bias: Some(false),
                grayscale_to_palette_color: false,
                mask_writes: Some(0),
            },
            DiffuseTexture: String::new(),
            NormalTexture: String::new(),
            SmoothSpecTexture: String::new(),
            GreyscaleTexture: String::new(),
            EnvmapTexture: None,
            GlowTexture: None,
            InnerLayerTexture: None,
            WrinklesTexture: None,
            DisplacementTexture: None,
            SpecularTexture: if version > 2 {
                Some(String::new())
            } else {
                None
            },
            LightingTexture: if version > 2 {
                Some(String::new())
            } else {
                None
            },
            FlowTexture: if version > 2 {
                Some(String::new())
            } else {
                None
            },
            DistanceFieldAlphaTexture: None,
            EnableEditorAlphaRef: false,
            RimLighting: if version < 8 { Some(false) } else { None },
            RimPower: if version < 8 { Some(0.0) } else { None },
            BackLightPower: if version < 8 { Some(0.0) } else { None },
            SubsurfaceLighting: if version < 8 { Some(false) } else { None },
            SubsurfaceLightingRolloff: if version < 8 { Some(0.0) } else { None },
            Translucency: if version >= 8 { Some(false) } else { None },
            TranslucencyThickObject: if version >= 8 { Some(false) } else { None },
            TranslucencyMixAlbedoWithSubsurfaceColor: if version >= 8 { Some(false) } else { None },
            TranslucencySubsurfaceColor: if version >= 8 {
                Some([1.0, 1.0, 1.0])
            } else {
                None
            },
            TranslucencyTransmissiveScale: if version >= 8 { Some(0.0) } else { None },
            TranslucencyTurbulence: if version >= 8 { Some(0.0) } else { None },
            SpecularEnabled: true,
            SpecularColor: [1.0, 1.0, 1.0],
            SpecularMult: 1.0,
            Smoothness: 0.5,
            FresnelPower: 5.0,
            WetnessControlSpecScale: 1.0,
            WetnessControlSpecPowerScale: 1.0,
            WetnessControlSpecMinvar: 0.0,
            WetnessControlEnvMapScale: if version < 10 { Some(1.0) } else { None },
            WetnessControlFresnelPower: 1.0,
            WetnessControlMetalness: 0.0,
            PBR: if version > 2 { Some(false) } else { None },
            CustomPorosity: if version >= 9 { Some(false) } else { None },
            PorosityValue: if version >= 9 { Some(0.0) } else { None },
            RootMaterialPath: String::new(),
            AnisoLighting: false,
            EmitEnabled: false,
            EmittanceColor: None,
            EmittanceMult: 1.0,
            ModelSpaceNormals: false,
            ExternalEmittance: false,
            LumEmittance: if version >= 12 { Some(0.0) } else { None },
            UseAdaptativeEmissive: None,
            AdaptativeEmissive_ExposureOffset: None,
            AdaptativeEmissive_FinalExposureMin: None,
            AdaptativeEmissive_FinalExposureMax: None,
            BackLighting: if version < 8 { Some(false) } else { None },
            ReceiveShadows: true,
            HideSecret: false,
            CastShadows: true,
            DissolveFade: false,
            AssumeShadowmask: false,
            Glowmap: false,
            EnvironmentMappingWindow: None,
            EnvironmentMappingEye: None,
            Hair: false,
            HairTintColor: [0.0, 0.0, 0.0],
            Tree: false,
            Facegen: false,
            SkinTint: false,
            Tessellate: false,
            DisplacementTextureBias: None,
            DisplacementTextureScale: None,
            TessellationPnScale: None,
            TessellationBaseFactor: None,
            TessellationFadeDistance: None,
            GrayscaleToPaletteScale: 1.0,
            SkewSpecularAlpha: Some(false),
            Terrain: Some(false),
            UnkInt1: None,
            TerrainThresholdFalloff: None,
            TerrainTilingDistance: None,
            TerrainRotationAngle: None,
        }
    }
}
