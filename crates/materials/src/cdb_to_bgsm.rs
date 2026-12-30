// CE2Material (Starfield .mat / MaterialsDB.cdb) to BGSM translation.
// Native port of `creation_lib.material_tools.cdb_to_bgsm.cdb_to_bgsm`. Emits an FO76-shaped BGSM at
// `TARGET_BGSM_VERSION`; the caller downgrades to FO4 via `downgrade_bgsm`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::base::BaseHeader;
use crate::bgsm::{self, BGSM_SIGNATURE, BgsmData};
use crate::cdb::{self, CdbPayload, ResourceId};
use crate::ce2::{self, Ce2MaterialPayload};
use crate::pbr::{self, PbrToSpecGlossParams};
use crate::sf_mat_bake;
use crate::sf_mat_json::merge_cdbs;
use rayon::prelude::*;

const TARGET_BGSM_VERSION: u32 = 22;

struct CachedCdb {
    payload: CdbPayload,
    by_resource_id: HashMap<ResourceId, u32>,
    object_index: ce2::ObjectIndex,
}

fn cdb_cache() -> &'static Mutex<HashMap<PathBuf, Arc<CachedCdb>>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<CachedCdb>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The base game's database at `cdb_path`, then those DLC and Creations keep beside it, in name order.
pub fn cdb_files(cdb_path: &Path) -> Vec<PathBuf> {
    let creations = cdb_path.parent().map(|materials| materials.join("creations"));
    let mut files: Vec<PathBuf> = creations
        .and_then(|dir| source_vfs::read_dir(dir).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|creation| creation.join("materialsbeta.cdb"))
        .filter(|cdb| source_vfs::is_file(cdb))
        .collect();
    files.sort_by_key(|path| path.to_string_lossy().to_ascii_lowercase());
    files.insert(0, cdb_path.to_path_buf());
    files
}

fn load_cdb(cdb_path: &Path) -> Result<Arc<CachedCdb>, String> {
    let cache = cdb_cache();
    if let Some(cached) = cache
        .lock()
        .map_err(|_| "cdb cache lock poisoned".to_string())?
        .get(cdb_path)
    {
        return Ok(Arc::clone(cached));
    }

    let payloads = cdb_files(cdb_path)
        .iter()
        .map(|path| {
            let bytes = source_vfs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
            cdb::parse_cdb(&bytes).map_err(|e| format!("{}: {e}", path.display()))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let (payload, _) = merge_cdbs(payloads).map_err(|e| e.to_string())?;
    let mut by_resource_id = HashMap::with_capacity(payload.objects.len());
    for obj in &payload.objects {
        let rid = obj.persistent_id;
        if rid.dir != 0 || rid.file != 0 || rid.ext != 0 {
            by_resource_id.insert(rid, obj.db_id);
        }
    }
    let cached = Arc::new(CachedCdb {
        object_index: ce2::ObjectIndex::new(&payload),
        payload,
        by_resource_id,
    });

    let mut guard = cache
        .lock()
        .map_err(|_| "cdb cache lock poisoned".to_string())?;
    Ok(Arc::clone(
        guard
            .entry(cdb_path.to_path_buf())
            .or_insert_with(|| cached),
    ))
}

/// `mat_path` is the game-relative material path, resolved against `cdb_path` like `MaterialsCDB.lookup_by_path`.
pub fn cdb_to_bgsm(cdb_path: &Path, mat_path: &str) -> Result<Vec<u8>, String> {
    let material = project_material(cdb_path, mat_path)?;
    let bgsm = build_bgsm(&material, mat_path)?;
    Ok(bgsm::write(&bgsm))
}

pub fn project_material(cdb_path: &Path, mat_path: &str) -> Result<Ce2MaterialPayload, String> {
    let cached = load_cdb(cdb_path)?;
    let canonical_path = canonical_material_path(mat_path);
    let db_id = [mat_path, canonical_path.as_str()]
        .into_iter()
        .find_map(|candidate| {
            cached
                .by_resource_id
                .get(&cdb::resource_id_from_path(candidate))
                .copied()
        })
        .ok_or_else(|| {
            format!("material not found in cdb: {mat_path} (canonical: {canonical_path})")
        })?;
    ce2::project_indexed(&cached.payload, &cached.object_index, db_id)
        .ok_or_else(|| format!("failed to project CE2 material for {mat_path}"))
}

pub struct SamplingMaterial {
    /// `materials/a/b.mat`; `None` when its folder is not among the given ones.
    pub path: Option<String>,
    pub payload: Ce2MaterialPayload,
}

/// Every material file of the database that samples a texture `wanted` accepts, by [`sf_mat_bake::texture_rel`] name.
/// The database holds only hashes of its files' paths: the file name comes back from the material's own name, the
/// folder (`a/b`, below `materials/`) from `folders`.
pub fn materials_sampling<'a>(
    cdb_path: &Path,
    folders: impl IntoIterator<Item = &'a str>,
    wanted: impl Fn(&str) -> bool + Sync,
) -> Result<Vec<SamplingMaterial>, String> {
    let cached = load_cdb(cdb_path)?;
    let prefixes: HashMap<u32, String> = folders
        .into_iter()
        .map(|folder| if folder.is_empty() { "materials/".to_owned() } else { format!("materials/{folder}/") })
        .map(|prefix| (cdb::resource_id_from_path(&prefix).dir, prefix))
        .collect();
    let files = cached.payload.objects.par_iter().filter(|o| o.persistent_id.ext == cdb::MAT_EXT && o.parent_db_id.is_none() && o.has_data);
    Ok(files
        .filter_map(|object| {
            let payload = ce2::project_indexed(&cached.payload, &cached.object_index, object.db_id)?;
            sf_mat_bake::material_textures(&payload).any(|texture| wanted(&texture)).then_some(())?;
            let path = prefixes
                .get(&object.persistent_id.dir)
                .map(|prefix| format!("{prefix}{}.mat", payload.name).to_ascii_lowercase())
                .filter(|path| cdb::resource_id_from_path(path) == object.persistent_id);
            Some(SamplingMaterial { path, payload })
        })
        .collect())
}

/// A material the database cannot project counts as lit.
pub fn starfield_material_is_effect(cdb_path: &Path, mat_path: &str) -> bool {
    project_material(cdb_path, mat_path).is_ok_and(|material| material.surface.effect)
}

/// Layerless materials (the `BlankNoRender` placeholders) and ones missing from the database bake to nothing.
/// An unreadable database counts every material as lit.
pub fn starfield_material_bakes_lit(cdb_path: &Path, mat_path: &str) -> bool {
    if load_cdb(cdb_path).is_err() {
        return true;
    }
    project_material(cdb_path, mat_path).is_ok_and(|material| !material.layers.is_empty() && !material.surface.effect)
}

/// Starfield also reads vertex colours as layer blend weights, which FO4 draws as a red and green tint.
/// A material the database cannot project counts as tinted.
pub fn starfield_material_tints_by_vertex_color(cdb_path: &Path, mat_path: &str) -> bool {
    project_material(cdb_path, mat_path)
        .map_or(true, |material| material.layers.iter().any(|layer| layer.material.use_vertex_color))
}

/// A material the database cannot project counts as reading them.
pub fn starfield_material_reads_vertex_color(cdb_path: &Path, mat_path: &str) -> bool {
    project_material(cdb_path, mat_path).map_or(true, |material| {
        material.layers.iter().any(|layer| layer.material.use_vertex_color)
            || material.blenders.iter().any(|blender| blender.bool_params[5])
    })
}

/// Only F4FS draws these. A material the database cannot project counts as not.
pub fn starfield_material_samples_second_uv(cdb_path: &Path, mat_path: &str) -> bool {
    project_material(cdb_path, mat_path).is_ok_and(|material| {
        material.layers.iter().map(|layer| &layer.uv_stream)
            .chain(material.blenders.iter().map(|blender| &blender.uv_stream))
            .any(|uv| uv.channel != 0)
    })
}

/// `[columns, rows]` of a single-layer material whose textures are a flipbook atlas; its meshes map the whole atlas onto a frame.
pub fn starfield_material_flipbook(cdb_path: &Path, mat_path: &str) -> Option<[u32; 2]> {
    match &project_material(cdb_path, mat_path).ok()?.layers[..] {
        [layer] => layer.flipbook.filter(|grid| *grid != [1, 1]),
        _ => None,
    }
}

fn canonical_material_path(path: &str) -> String {
    let normalized = path
        .trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0')
        .replace('/', "\\");
    let without_data = if normalized
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data\\"))
    {
        &normalized[5..]
    } else {
        &normalized
    };
    if without_data
        .get(..10)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("materials\\"))
    {
        without_data.to_owned()
    } else {
        format!("Materials\\{without_data}")
    }
}

fn build_bgsm(material: &Ce2MaterialPayload, mat_path: &str) -> Result<BgsmData, String> {
    if material.layers.len() > 1 || !material.blenders.is_empty() {
        return Err(format!(
            "CE2Material {mat_path:?} requires layer/mask baking before FO4 emission ({} layers, {} blenders)",
            material.layers.len(),
            material.blenders.len()
        ));
    }
    if !material.conversion_blockers.is_empty() {
        return Err(format!(
            "CE2Material {mat_path:?}: {}",
            material.conversion_blockers.join("; ")
        ));
    }
    let layer = material
        .layers
        .last()
        .ok_or_else(|| format!("CE2Material {mat_path:?} has no layers"))?;
    if layer.texture_set.diffuse.is_empty() || layer.texture_set.normal.is_empty() {
        return Err(format!(
            "CE2Material {mat_path:?} has no resolved diffuse/normal pair"
        ));
    }
    let unsupported: Vec<_> = [
        ("roughness", &layer.texture_set.rough),
        ("metalness", &layer.texture_set.metal),
        ("AO", &layer.texture_set.ao),
        ("opacity", &layer.texture_set.opacity),
        ("emissive", &layer.texture_set.emissive),
    ]
    .into_iter()
    .filter_map(|(name, path)| (!path.is_empty()).then_some(name))
    .collect();
    if !unsupported.is_empty() || layer.material.metalness != 0.0 {
        let mut unsupported = unsupported;
        if layer.material.metalness != 0.0 {
            unsupported.push("material metalness");
        }
        return Err(format!(
            "CE2Material {mat_path:?} requires texture baking: {}",
            unsupported.join(", ")
        ));
    }

    let params = PbrToSpecGlossParams {
        ao_multiplier: 1.0,
        specular_multiplier: 1.0,
        gloss_multiplier: 1.0,
    };
    let albedo_bytes = pbr::f32_vec_to_bytes(&[1.0, 1.0, 1.0]);
    let metallic_bytes = pbr::f32_vec_to_bytes(&[layer.material.metalness]);
    let roughness_bytes = pbr::f32_vec_to_bytes(&[1.0 - layer.material.smoothness]);
    let converted = pbr::convert_buffers(
        &albedo_bytes,
        &metallic_bytes,
        &roughness_bytes,
        None,
        1,
        params,
    )
    .map_err(|e| e.to_string())?;
    let spec_color = [
        converted.specular[0],
        converted.specular[1],
        converted.specular[2],
    ];
    let smoothness = converted.gloss[0];

    let header = default_header(TARGET_BGSM_VERSION);
    let mut bgsm = default_bgsm(header);

    bgsm.header.u_scale = layer.uv_stream.scale_u;
    bgsm.header.v_scale = layer.uv_stream.scale_v;
    bgsm.header.u_offset = layer.uv_stream.offset_u;
    bgsm.header.v_offset = layer.uv_stream.offset_v;
    bgsm.header.tile_u = layer.uv_stream.address_mode == 0;
    bgsm.header.tile_v = layer.uv_stream.address_mode == 0;

    bgsm.DiffuseTexture = layer.texture_set.diffuse.clone();
    bgsm.NormalTexture = layer.texture_set.normal.clone();

    bgsm.SpecularColor = spec_color;
    bgsm.Smoothness = smoothness;

    if layer.material.emissive_multiplier > 0.0 && layer.material.emissive_color != [0.0, 0.0, 0.0]
    {
        bgsm.EmitEnabled = true;
        bgsm.EmittanceColor = Some(layer.material.emissive_color);
        bgsm.EmittanceMult = layer.material.emissive_multiplier;
    }

    bgsm.header.alpha = layer.material.alpha;

    Ok(bgsm)
}

pub(crate) fn default_header(version: u32) -> BaseHeader {
    BaseHeader {
        signature: BGSM_SIGNATURE,
        version,
        tile_u: true,
        tile_v: true,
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
        // version (22) >= 10, so env_mapping and env_mapping_mask_scale are dead; depth_bias is live.
        env_mapping: None,
        env_mapping_mask_scale: None,
        depth_bias: Some(false),
        grayscale_to_palette_color: false,
        mask_writes: Some(63),
    }
}

/// The BGSM a FO4 texture set without a material of its own stands for. `alpha` is its blend flag, test flag and
/// test threshold.
pub fn fo4_texture_set_bgsm(diffuse: &str, normal: &str, smooth_spec: &str, decal: bool, (blend, test, threshold): (bool, bool, u8)) -> BgsmData {
    let mut header = default_header(FO4_BGSM_VERSION);
    header.decal = decal;
    header.alpha_blend_mode0 = u8::from(blend);
    header.alpha_test = test;
    header.alpha_test_ref = threshold;
    header.env_mapping = Some(false);
    header.env_mapping_mask_scale = Some(1.0);
    header.depth_bias = None;
    BgsmData { DiffuseTexture: diffuse.into(), NormalTexture: normal.into(), SmoothSpecTexture: smooth_spec.into(), ..default_bgsm(header) }
}

const FO4_BGSM_VERSION: u32 = 2;

pub(crate) fn default_bgsm(header: BaseHeader) -> BgsmData {
    let v = header.version;
    let is_fo76 = v > 2;
    BgsmData {
        header,
        DiffuseTexture: String::new(),
        NormalTexture: String::new(),
        SmoothSpecTexture: String::new(),
        GreyscaleTexture: String::new(),
        EnvmapTexture: if is_fo76 { None } else { Some(String::new()) },
        GlowTexture: if is_fo76 { Some(String::new()) } else { None },
        InnerLayerTexture: if is_fo76 { None } else { Some(String::new()) },
        WrinklesTexture: if is_fo76 { Some(String::new()) } else { None },
        DisplacementTexture: if is_fo76 { None } else { Some(String::new()) },
        SpecularTexture: if is_fo76 { Some(String::new()) } else { None },
        LightingTexture: if is_fo76 { Some(String::new()) } else { None },
        FlowTexture: if is_fo76 { Some(String::new()) } else { None },
        DistanceFieldAlphaTexture: if v >= 17 { Some(String::new()) } else { None },
        EnableEditorAlphaRef: false,
        RimLighting: if v >= 8 { None } else { Some(false) },
        RimPower: if v >= 8 { None } else { Some(2.0) },
        BackLightPower: if v >= 8 { None } else { Some(0.0) },
        SubsurfaceLighting: if v >= 8 { None } else { Some(false) },
        SubsurfaceLightingRolloff: if v >= 8 { None } else { Some(0.3) },
        Translucency: if v >= 8 { Some(false) } else { None },
        TranslucencyThickObject: if v >= 8 { Some(false) } else { None },
        TranslucencyMixAlbedoWithSubsurfaceColor: if v >= 8 { Some(false) } else { None },
        TranslucencySubsurfaceColor: if v >= 8 { Some([1.0, 1.0, 1.0]) } else { None },
        TranslucencyTransmissiveScale: if v >= 8 { Some(0.0) } else { None },
        TranslucencyTurbulence: if v >= 8 { Some(0.0) } else { None },
        SpecularEnabled: true,
        SpecularColor: [1.0, 1.0, 1.0],
        SpecularMult: 1.0,
        Smoothness: 0.5,
        FresnelPower: 5.0,
        WetnessControlSpecScale: -0.95,
        WetnessControlSpecPowerScale: 0.5,
        WetnessControlSpecMinvar: 0.2,
        WetnessControlEnvMapScale: if v >= 10 { None } else { Some(1.0) },
        WetnessControlFresnelPower: 1.6,
        WetnessControlMetalness: 0.0,
        PBR: if is_fo76 { Some(true) } else { None },
        CustomPorosity: if v >= 9 { Some(false) } else { None },
        PorosityValue: if v >= 9 { Some(0.0) } else { None },
        RootMaterialPath: String::new(),
        AnisoLighting: false,
        EmitEnabled: false,
        EmittanceColor: None,
        EmittanceMult: 1.0,
        ModelSpaceNormals: false,
        ExternalEmittance: false,
        LumEmittance: if v >= 12 { Some(0.0) } else { None },
        UseAdaptativeEmissive: if v >= 13 { Some(false) } else { None },
        AdaptativeEmissive_ExposureOffset: if v >= 13 { Some(0.0) } else { None },
        AdaptativeEmissive_FinalExposureMin: if v >= 13 { Some(0.0) } else { None },
        AdaptativeEmissive_FinalExposureMax: if v >= 13 { Some(0.0) } else { None },
        BackLighting: if v >= 8 { None } else { Some(false) },
        ReceiveShadows: true,
        HideSecret: false,
        CastShadows: true,
        DissolveFade: false,
        AssumeShadowmask: false,
        Glowmap: false,
        EnvironmentMappingWindow: if v < 7 { Some(false) } else { None },
        EnvironmentMappingEye: if v < 7 { Some(false) } else { None },
        Hair: false,
        HairTintColor: [0.0, 0.0, 0.0],
        Tree: false,
        Facegen: false,
        SkinTint: false,
        Tessellate: false,
        DisplacementTextureBias: if v < 3 { Some(0.0) } else { None },
        DisplacementTextureScale: if v < 3 { Some(0.0) } else { None },
        TessellationPnScale: if v < 3 { Some(0.0) } else { None },
        TessellationBaseFactor: if v < 3 { Some(0.0) } else { None },
        TessellationFadeDistance: if v < 3 { Some(0.0) } else { None },
        GrayscaleToPaletteScale: 1.0,
        SkewSpecularAlpha: if v >= 1 { Some(false) } else { None },
        Terrain: if v >= 3 { Some(false) } else { None },
        UnkInt1: None,
        TerrainThresholdFalloff: None,
        TerrainTilingDistance: None,
        TerrainRotationAngle: None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use crate::ce2::{
        Ce2LayerPayload, Ce2MaterialPropsPayload, Ce2TextureSetPayload, Ce2UvStreamPayload,
    };

    fn layer(smoothness: f32, metalness: f32) -> Ce2LayerPayload {
        Ce2LayerPayload {
            material: Ce2MaterialPropsPayload {
                smoothness,
                metalness,
                emissive_color: [0.0, 0.0, 0.0],
                emissive_multiplier: 0.0,
                alpha: 1.0,
                color: [1.0, 1.0, 1.0, 0.0],
                color_mode: 1,
                use_vertex_color: false,
            },
            texture_set: Ce2TextureSetPayload {
                diffuse: "tex_d.dds".to_owned(),
                normal: "tex_n.dds".to_owned(),
                opacity: String::new(),
                rough: String::new(),
                metal: String::new(),
                ao: String::new(),
                emissive: String::new(),
                replacements: Default::default(),
                normal_intensity: 1.0,
            },
            uv_stream: Ce2UvStreamPayload {
                scale_u: 1.0,
                scale_v: 1.0,
                offset_u: 0.0,
                offset_v: 0.0,
                channel: 0,
                address_mode: 0,
            },
            flipbook: None,
            name: String::new(),
        }
    }

    fn material(layers: Vec<Ce2LayerPayload>) -> Ce2MaterialPayload {
        Ce2MaterialPayload {
            name: "test".to_owned(),
            object_path: String::new(),
            layers,
            blenders: Vec::new(),
            lod_materials: Vec::new(),
            conversion_blockers: Vec::new(),
            surface: Default::default(),
        }
    }

    #[test]
    fn single_layer_lands_at_fo76_v22_and_empty_errors() {
        let mat = material(vec![layer(0.6, 0.0)]);
        let bgsm = build_bgsm(&mat, "materials\\gun.mat").expect("builds");
        assert_eq!(bgsm.header.version, 22);
        assert_eq!(bgsm.DiffuseTexture, "tex_d.dds");
        assert_eq!(bgsm.NormalTexture, "tex_n.dds");
        assert!((bgsm.Smoothness - 0.6).abs() < 1e-5, "{}", bgsm.Smoothness);

        let mat = material(Vec::new());
        let err = build_bgsm(&mat, "materials\\bad.mat").expect_err("no layers");
        assert!(err.contains("has no layers"), "{err}");
    }

    #[test]
    fn single_layer_preserves_uv_transform_and_clamp_addressing() {
        let mut layer = layer(0.5, 0.0);
        layer.uv_stream.scale_u = 40.0;
        layer.uv_stream.offset_u = 0.25;
        layer.uv_stream.offset_v = -0.5;
        layer.uv_stream.address_mode = 1;
        let bgsm = build_bgsm(&material(vec![layer]), "uv.mat").unwrap();
        let reloaded = bgsm::parse(&bgsm::write(&bgsm)).unwrap();
        assert_eq!(reloaded.header.u_scale, 40.0);
        assert_eq!(reloaded.header.u_offset, 0.25);
        assert_eq!(reloaded.header.v_offset, -0.5);
        assert!(!reloaded.header.tile_u && !reloaded.header.tile_v);
    }

    #[test]
    fn single_layer_rejects_unbaked_channels_and_unprojected_components() {
        for channel in 0..5 {
            let mut layer = layer(0.5, 0.0);
            let slots = [
                &mut layer.texture_set.rough,
                &mut layer.texture_set.metal,
                &mut layer.texture_set.ao,
                &mut layer.texture_set.opacity,
                &mut layer.texture_set.emissive,
            ];
            *slots.into_iter().nth(channel).unwrap() = "source.dds".to_owned();
            assert!(
                build_bgsm(&material(vec![layer]), "single.mat")
                    .unwrap_err()
                    .contains("requires texture baking")
            );
        }
        let metallic = material(vec![layer(0.5, 1.0)]);
        assert!(
            build_bgsm(&metallic, "single.mat")
                .unwrap_err()
                .contains("material metalness")
        );
        let mut mat = material(vec![layer(0.5, 0.0)]);
        mat.conversion_blockers
            .push("unprojected UV channel".to_owned());
        assert!(
            build_bgsm(&mat, "single.mat")
                .unwrap_err()
                .contains("unprojected UV channel")
        );
    }

    pub(crate) fn sample_mats(root: &Path, count: usize) -> Vec<String> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if source_vfs::is_dir(&path) {
                    walk(&path, root, out);
                } else if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("mat")) {
                    out.push(path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
                }
            }
        }
        let mut all = Vec::new();
        walk(&root.join("materials"), root, &mut all);
        all.sort_by_key(|path| path.to_ascii_lowercase());
        let step = (all.len() / count).max(1);
        all.into_iter().step_by(step).take(count).collect()
    }

    pub(crate) fn starfield_root() -> PathBuf {
        if let Ok(root) = std::env::var("SF_PROBE_ROOT") {
            return Path::new(&root).join("extracted/starfield");
        }
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extracted/starfield")
    }

    #[test]
    fn a_creations_materials_are_found_beside_the_base_games() {
        let root = tempfile::tempdir().unwrap();
        let materials = root.path().join("materials");
        std::fs::create_dir_all(materials.join("creations/addon")).unwrap();
        let base = materials.join("materialsbeta.cdb");
        let (rock, tire): (&[(u32, &str)], &[(u32, &str)]) = (&[(0, "textures/rock_color.dds")], &[(0, "textures/tire_color.dds")]);
        std::fs::write(&base, crate::synthetic::synthetic_cdb(&[("materials/a/rock.mat", rock)])).unwrap();
        std::fs::write(
            materials.join("creations/addon/materialsbeta.cdb"),
            crate::synthetic::synthetic_cdb(&[("materials/a/rock.mat", tire), ("materials/b/tire.mat", tire)]),
        )
        .unwrap();
        let textures = |mat: &str| sf_mat_bake::material_textures(&project_material(&base, mat).unwrap()).collect::<Vec<_>>();
        assert!(textures("Materials/b/Tire.mat").iter().any(|texture| texture.contains("tire_color")));
        assert!(textures("materials/a/rock.mat").iter().all(|texture| texture.contains("rock_color")));
    }

    #[test]
    #[ignore = "requires extracted Starfield materials"]
    fn indexed_projection_matches_a_fresh_projection() {
        let root = starfield_root();
        let cdb = root.join("materials/materialsbeta.cdb");
        let cached = load_cdb(&cdb).unwrap();
        let sample = sample_mats(&root, 300);
        let started = std::time::Instant::now();
        let mut projected = 0;
        for path in &sample {
            let Some(&db_id) = cached.by_resource_id.get(&cdb::resource_id_from_path(path)) else { continue };
            let fresh = ce2::project(&cached.payload, db_id).map(|m| serde_json::to_string(&m).unwrap());
            let indexed = ce2::project_indexed(&cached.payload, &cached.object_index, db_id)
                .map(|m| serde_json::to_string(&m).unwrap());
            assert_eq!(fresh, indexed, "{path}");
            projected += usize::from(fresh.is_some());
        }
        println!("{projected}/{} projected identically in {:?}", sample.len(), started.elapsed());
        assert!(projected > 100);
    }

    #[test]
    #[ignore = "requires extracted Starfield materials"]
    fn real_lit_bakes_exclude_glass_effects_and_layerless_blanks() {
        let cdb = starfield_root().join("materials/materialsbeta.cdb");
        for (mat, lit) in [
            (r"Materials\Architecture\City\NewAtlantis\NAPaintScuffed01_Grey02.mat", true),
            (r"Materials\Common\Glass\GlassCleanOpaqueDark01.mat", true),
            (r"Materials\Common\Glass\GlassCleanTransparent01.mat", false),
            (r"Materials\Architecture\City\NewAtlantis\NAPlasticPlainTranslucent01.mat", false),
            (r"Materials\Common\Utility\BasePlaceholder\BlankNoRender01.mat", false),
            (r"Materials\NoSuchMaterial.mat", false),
        ] {
            assert_eq!(starfield_material_bakes_lit(&cdb, mat), lit, "{mat}");
        }
        assert!(starfield_material_bakes_lit(Path::new("missing/materialsbeta.cdb"), r"Materials\NoSuchMaterial.mat"));
    }
}
