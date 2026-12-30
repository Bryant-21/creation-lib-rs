use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use materials_native::base::BaseHeader;
use materials_native::{bgem, bgsm};

use crate::lit_transparency;
use crate::material_swaps::{self, MaterialSwap, SwapTarget};
use crate::model::{NifBlock, NifFile, NifValue};

const SLSF1_SPECULAR: u64 = 1 << 0;
const SLSF1_GREYSCALE_COLOR: u64 = 1 << 4;
const SLSF1_GREYSCALE_ALPHA: u64 = 1 << 5;
const SLSF1_ENVIRONMENT_MAPPING: u64 = 1 << 7;
const SLSF1_RECEIVE_SHADOWS: u64 = 1 << 8;
#[cfg(test)]
const SLSF1_CAST_SHADOWS: u64 = 1 << 9;
const SLSF1_MODEL_SPACE_NORMALS: u64 = 1 << 12;
/// Skyrim lights and blends in gamma space, FO4 in linear.
const SKYRIM_GAMMA: f32 = 2.2;
const SLSF1_OWN_EMIT: u64 = 1 << 22;
const SLSF1_ANY_DECAL: u64 = (1 << 26) | (1 << 27);
const SLSF1_EXTERNAL_EMIT: u64 = 1 << 29;
const SLSF1_ZBUFFER_TEST: u64 = 1 << 31;
const SLSF2_ZBUFFER_WRITE: u64 = 1 << 0;
const SLSF2_DOUBLE_SIDED: u64 = 1 << 4;
const SLSF2_GLOW_MAP: u64 = 1 << 6;
const SLSF2_ASSUME_SHADOWMASK: u64 = 1 << 7;
const SLSF2_PREMULT_ALPHA: u64 = 1 << 19;
const SLSF2_ANISOTROPIC_LIGHTING: u64 = 1 << 21;
const SLSF2_BACK_LIGHTING: u64 = 1 << 27;
const SLSF2_TREE_ANIM: u64 = 1 << 29;
const NI_ALPHA_BLEND: u64 = 1 << 0;
const NI_ALPHA_TEST: u64 = 1 << 9;
const DEFAULT_NI_ALPHA_FLAGS: u64 = 4844;
const DEFAULT_ALPHA_THRESHOLD: u8 = 128;
const VF_VERTEX: i64 = 0x0001;
const VF_SKINNED: i64 = 0x0040;
const VF_FULL_PRECISION: i64 = 0x0400;
const SLSF1_VERTEX_ALPHA: u64 = 1 << 3;
const SLSF2_VERTEX_COLORS: u64 = 1 << 5;
const SHADER_TYPE_FACEGEN: u64 = 4;
const SHADER_TYPE_SKIN_TINT: u64 = 5;
const SHADER_TYPE_HAIR_TINT: u64 = 6;
const SHADER_TYPE_EYE_ENVMAP: u64 = 16;
/// FO4's hair color gradient, the palette every HCLF picks a row of.
const FO4_HAIR_PALETTE_TEXTURE: &str = "Actors/Character/Hair/HairColor_LGrad_d.dds";
/// `textures/<this>/HeadParts/<diffuse>` holds the palette-greyscale copy of each Skyrim hair diffuse, published by
/// `convert_face`.
pub const SKYRIM_HEAD_PART_NAMESPACE: &str = "Skyrim";
pub const SKYRIM_HEAD_PART_ASSETS: &str = "actors/character/character assets/";

pub fn is_skyrim_head_part_asset(path: &Path) -> bool {
    path.to_string_lossy().replace('\\', "/").to_ascii_lowercase().contains(&format!("meshes/{SKYRIM_HEAD_PART_ASSETS}"))
}
const SLSF1_SKIN_TINT: u64 = 1 << 21;

// Keep shared meanings only: Skyrim's remappable texture, lighting and LOD bits would otherwise
// enable unrelated FO4 tessellation, dismemberment or VATS.
const FO4_FLAGS_1_STATIC_MASK: u64 = (1 << 0)
    | (1 << 3)
    | (1 << 4)
    | (1 << 5)
    | (1 << 6)
    | (1 << 7)
    | (1 << 9)
    | (1 << 12)
    | (1 << 13)
    | (1 << 14)
    | (1 << 15)
    | (1 << 16)
    | (1 << 20)
    | (1 << 22)
    | (1 << 23)
    | (1 << 24)
    | (1 << 26)
    | (1 << 27)
    | (1 << 29)
    | (1 << 30)
    | (1 << 31);
const FO4_FLAGS_2_STATIC_MASK: u64 = (1 << 0)
    | (1 << 3)
    | (1 << 4)
    | (1 << 5)
    | (1 << 6)
    | (1 << 10)
    | (1 << 11)
    | (1 << 12)
    | (1 << 13)
    | (1 << 14)
    | (1 << 16)
    | (1 << 18)
    | (1 << 19)
    | (1 << 24)
    | (1 << 29)
    | (1 << 30);

#[derive(Debug, Default)]
pub(crate) struct MaterialSynthesisReport {
    pub emitted: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AlphaSettings {
    pub(crate) blend: bool,
    pub(crate) source_blend_mode: u32,
    pub(crate) destination_blend_mode: u32,
    pub(crate) test: bool,
    pub(crate) threshold: u8,
}

pub(crate) fn validate_unskinned_geometry(nif: &NifFile) -> Result<(), String> {
    for block in &nif.blocks {
        if matches!(
            block.type_name.as_str(),
            "BSDynamicTriShape" | "NiSkinInstance" | "BSDismemberSkinInstance"
        ) {
            return Err(format!(
                "Skyrim NIF conversion excludes dynamic/skinned block {} ({})",
                block.block_id, block.type_name
            ));
        }
        if is_geometry(block) && shape_is_skinned(block) {
            return Err(format!(
                "Skyrim static NIF conversion excludes skinned geometry block {} ({})",
                block.block_id, block.type_name
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_supported_geometry(nif: &NifFile) -> Result<(), String> {
    for block in &nif.blocks {
        if block.type_name == "BSDynamicTriShape" && !shape_is_skinned(block) {
            return Err(format!(
                "Skyrim NIF conversion excludes unskinned dynamic block {} ({})",
                block.block_id, block.type_name
            ));
        }
    }
    Ok(())
}

pub(crate) fn contains_skinned_geometry(nif: &NifFile) -> bool {
    nif.blocks.iter().any(|block| {
        matches!(
            block.type_name.as_str(),
            "NiSkinInstance" | "BSDismemberSkinInstance"
        ) || (is_geometry(block) && shape_is_skinned(block))
    })
}

pub(crate) fn load_static_tree_fallback(
    source_path: &Path,
    nif: &NifFile,
) -> Result<Option<(NifFile, PathBuf)>, crate::io::ReadError> {
    if !nif
        .blocks
        .iter()
        .any(|block| block.type_name == "BSTreeNode")
    {
        return Ok(None);
    }
    let Some(parent) = source_path.parent() else {
        return Ok(None);
    };
    let Some(stem) = source_path.file_stem().and_then(|stem| stem.to_str()) else {
        return Ok(None);
    };
    let fallback_path = parent
        .join("switchnodechildren")
        .join(format!("{stem}_1.nif"));
    if !source_vfs::is_file(&fallback_path) {
        return Ok(None);
    }
    let fallback = NifFile::load(fallback_path.clone())?;
    if validate_unskinned_geometry(&fallback).is_err()
        || !fallback.blocks.iter().any(|block| is_geometry(block))
    {
        return Ok(None);
    }
    Ok(Some((fallback, fallback_path)))
}

/// A BSTreeNode tree without a static switch child: its skin only carries wind sway, so each skinned shape bakes
/// to its bind-pose static geometry. Returns the number of baked shapes.
pub(crate) fn bake_rest_pose_tree_skin(nif: &mut NifFile) -> Result<usize, String> {
    if nif.blocks.iter().any(|block| block.type_name == "BSDynamicTriShape") {
        return Err("tree has dynamic geometry".into());
    }
    let skinned = nif
        .blocks
        .iter()
        .filter(|block| is_geometry(block) && shape_is_skinned(block))
        .map(|block| block.block_id)
        .collect::<Vec<_>>();
    let mut skin_blocks = Vec::new();
    for shape in &skinned {
        skin_blocks.extend(crate::skin::bake_bind_pose_skin_to_static(nif, *shape)?);
    }
    skin_blocks.sort_unstable();
    skin_blocks.dedup();
    nif.remove_blocks(&skin_blocks);
    validate_unskinned_geometry(nif)?;
    Ok(skinned.len())
}

/// Skyrim's Autoplay graph sits at `GenericBehaviors\Autoplay.hkx`; FO4 ships it as
/// `GenericBehaviors\Autoplay\Autoplay.hkx`. With the Skyrim path FO4 finds no graph and particle emitters never emit.
pub(crate) const FO4_AUTOPLAY_GRAPH: &str = r"GenericBehaviors\Autoplay\Autoplay.hkx";

pub(crate) fn retarget_autoplay_behavior_graph(nif: &mut NifFile) -> bool {
    let mut changed = false;
    for block in &mut nif.blocks {
        let skyrim_autoplay = block.type_name == "BSBehaviorGraphExtraData"
            && matches!(block.get_field("Behaviour Graph File"),
                Some(NifValue::String(path)) if path.replace('/', "\\").eq_ignore_ascii_case(r"GenericBehaviors\Autoplay.hkx"));
        if skyrim_autoplay {
            block.set_field(
                "Behaviour Graph File",
                NifValue::String(FO4_AUTOPLAY_GRAPH.into()),
            );
            changed = true;
        }
    }
    changed
}

pub(crate) fn normalize_static_geometry(nif: &mut NifFile) -> usize {
    let mut normalized = 0;
    for block in &mut nif.blocks {
        if !is_geometry(block) || shape_is_skinned(block) {
            continue;
        }
        let triangle_count = array_len(block.get_field("Triangles"));
        let vertex_count = array_len(block.get_field("Vertex Data"));
        block.set_field("Num Triangles", NifValue::UInt(triangle_count as u64));
        block.set_field("Num Vertices", NifValue::UInt(vertex_count as u64));
        retarget_static_vertex_desc(block);
        for key in [
            "Particle Data Size",
            "Particle Vertices",
            "Particle Normals",
            "Particle Triangles",
        ] {
            remove_bare_field(block, key);
        }
        if block.type_name == "BSSubIndexTriShape" {
            let segments = array_len(block.get_field("Segment"));
            block.set_field("Num Segments", NifValue::UInt(segments as u64));
            block.set_field("Total Segments", NifValue::UInt(segments as u64));
        }
        normalized += 1;
    }
    normalized
}

fn retarget_static_vertex_desc(block: &mut NifBlock) {
    let Some(source_desc) = block.get_field("Vertex Desc").map(NifValue::as_i64) else {
        return;
    };
    let attributes = (source_desc >> 44) & 0xFFF;
    if attributes & VF_VERTEX == 0 || attributes & VF_FULL_PRECISION != 0 {
        return;
    }

    let mut target_desc = source_desc as u64;
    let source_stride = target_desc & 0xF;
    // Skyrim lays out a 16-byte float position, so every other attribute starts at dword 4 or later; a smaller
    // offset (or stride) means the desc is already FO4's.
    let already_fo4 = source_stride < 4
        || (8..=36).step_by(4).any(|shift| matches!((target_desc >> shift) & 0xF, 1..=3));
    if already_fo4 {
        return;
    }
    target_desc = (target_desc & !0xF) | (source_stride - 2);
    for shift in (8..=36).step_by(4) {
        let source_offset = (target_desc >> shift) & 0xF;
        if source_offset >= 2 {
            target_desc = (target_desc & !(0xF << shift)) | ((source_offset - 2) << shift);
        }
    }
    block.set_field("Vertex Desc", NifValue::UInt(target_desc));
}

const MATERIAL_NAME_FIELD: &str = "__B21MaterialName";

// Material sidecars are named `<nif>_<name>` and the NIF phase reserves those names. Passes that renumber blocks
// before synthesis would lose the name, so it rides on the shader block.
pub(crate) fn tag_material_name(block: &mut NifBlock, name: String) {
    block.set_field(MATERIAL_NAME_FIELD, NifValue::String(name));
}

pub(crate) fn tag_source_shader_ids(nif: &mut NifFile) {
    for block in &mut nif.blocks {
        if matches!(
            block.type_name.as_str(),
            "BSLightingShaderProperty" | "BSEffectShaderProperty"
        ) {
            let source_id = block.block_id;
            tag_material_name(block, source_id.to_string());
        }
    }
}

pub(crate) fn synthesize_fo4_materials(
    nif: &mut NifFile,
    source_path: &Path,
    output_root: &Path,
    skin_textures: &HashMap<String, String>,
    swap_targets: &[SwapTarget<'_>],
) -> Result<MaterialSynthesisReport, std::io::Error> {
    let mut result = MaterialSynthesisReport::default();
    let mut converted_effects = false;
    let mut blend_dropped = std::collections::HashSet::new();
    let swaps = swapped_shaders(nif, source_path, swap_targets);
    // Records swapping one shape repeat its own material and a replacement: each path is written once (first shader
    // wins), or the publisher rejects the duplicate.
    let mut claimed = std::collections::HashSet::new();
    let mut claim = |path: &Path| claimed.insert(path.to_string_lossy().to_ascii_lowercase());
    let shader_ids = nif
        .blocks
        .iter()
        .filter(|block| {
            matches!(
                block.type_name.as_str(),
                "BSLightingShaderProperty" | "BSEffectShaderProperty"
            )
        })
        .map(|block| block.block_id)
        .collect::<Vec<_>>();
    let mut name_ids = shader_ids
        .iter()
        .map(|&id| match nif.blocks[id].fields.shift_remove(MATERIAL_NAME_FIELD) {
            Some(NifValue::String(name)) => Some(name),
            _ => None,
        })
        .collect::<Vec<_>>();
    // Untagged shaders (cloned after tagging) must not overwrite a tagged sidecar.
    let mut used = std::collections::HashSet::new();
    for name_id in &mut name_ids {
        if name_id.as_ref().is_some_and(|name| !used.insert(name.clone())) {
            *name_id = None;
        }
    }
    for (name_id, &shader_id) in name_ids.iter_mut().zip(&shader_ids) {
        if name_id.is_none() {
            let mut candidate = shader_id;
            while !used.insert(candidate.to_string()) {
                candidate += 1;
            }
            *name_id = Some(candidate.to_string());
        }
    }

    for (shader_id, name_id) in shader_ids.into_iter().zip(name_ids.into_iter().flatten()) {
        let Some(mut shader) = nif.get_block(shader_id).cloned() else {
            continue;
        };
        let skinned_msn = shader.type_name == "BSLightingShaderProperty"
            && numeric(shader.get_field("Shader Flags 1")).unwrap_or(0) & SLSF1_MODEL_SPACE_NORMALS
                != 0
            && nif.blocks.iter().any(|block| {
                is_geometry(block)
                    && shape_is_skinned(block)
                    && block_ref(block.get_field("Shader Property")) == Some(shader_id)
            });
        let skin_tint = skinned_msn && keep_skin_tint(nif, shader_id, skin_textures);
        if skinned_msn {
            if !skin_tint {
                reduce_to_skinned_msn_technique(nif, shader_id);
            }
            shader = nif.blocks[shader_id].clone();
        }
        let mut alpha = linked_alpha_settings(nif, shader_id);
        if numeric(shader.get_field("Shader Type")) == Some(SHADER_TYPE_EYE_ENVMAP)
            && let Some(settings) = alpha.as_mut().filter(|settings| settings.blend && !settings.test)
        {
            blend_to_alpha_test(nif, shader_id, settings);
        }
        let swap = swaps.get(&shader_id);
        if swap.is_none()
            && let Some((material, flags_1, flags_2)) = lit_effect_material(nif, &shader, shader_id, alpha, &|diffuse| source_texture_file(source_path, diffuse))
        {
            let output_path = material_output_path(output_root, source_path, &name_id, "bgem");
            if let Some(parent) = output_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&output_path, bgem::write(&material))?;
            let material_name = material_game_path(&output_path);
            lit_transparency::convert_lit_shader_to_effect(nif, shader_id, material_name, &material, flags_1, flags_2);
            converted_effects = true;
            result.emitted.push(output_path);
            continue;
        }
        if lit_shape_has_holes(nif, &shader, shader_id, alpha, &|diffuse| source_texture_file(source_path, diffuse))
            && let Some(settings) = alpha.as_mut()
        {
            blend_to_alpha_test(nif, shader_id, settings);
        }
        let extension = if shader.type_name == "BSEffectShaderProperty" {
            "bgem"
        } else {
            "bgsm"
        };
        let output_path = match swap {
            Some(swaps) => output_root.join(swaps[0].original.replace('\\', "/")),
            None => material_output_path(output_root, source_path, &name_id, extension),
        };
        let write = swap.is_none() || claim(&output_path);
        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let bytes = if extension == "bgem" {
            bgem::write(&effect_material(&shader, alpha))
        } else {
            let textures = shader_texture_paths(nif, &shader);
            if textures.is_empty() {
                result.warnings.push(format!(
                    "Skyrim shader block {shader_id} has no readable BSShaderTextureSet; emitted a default BGSM"
                ));
            }
            let flags_1 = numeric(shader.get_field("Shader Flags 1")).unwrap_or(0);
            if alpha.is_some_and(|settings| settings.blend && !settings.test) && flags_1 & SLSF1_ANY_DECAL == 0 {
                blend_dropped.insert(shader_id);
            }
            let hair_palette = numeric(shader.get_field("Shader Type")) == Some(SHADER_TYPE_HAIR_TINT) && is_skyrim_head_part_asset(source_path);
            let material = |textures: &[String]| {
                let mut material = lighting_material(&shader, textures, alpha);
                fit_emission(&mut material, &shader, source_path);
                if skin_tint {
                    bgsm::apply_skin_tint(&mut material);
                }
                if hair_palette {
                    use_hair_palette(&mut material);
                }
                bgsm::write(&material)
            };
            for swap in swap.into_iter().flatten() {
                let replacement = output_root.join(swap.replacement.replace('\\', "/"));
                if !claim(&replacement) {
                    continue;
                }
                let mut swapped = textures.clone();
                swapped.resize(swapped.len().max(8), String::new());
                for (slot, path) in [(0, &swap.diffuse), (1, &swap.normal), (7, &swap.smooth_spec)] {
                    swapped[slot] = normalize_texture(path);
                }
                std::fs::write(&replacement, material(&swapped))?;
                result.emitted.push(replacement);
            }
            material(&textures)
        };
        if write {
            std::fs::write(&output_path, bytes)?;
        }

        let material_name = material_game_path(&output_path);
        if let Some(target) = nif.blocks.get_mut(shader_id) {
            let skyrim_flags_1 = numeric(target.get_field("Shader Flags 1")).unwrap_or(0);
            let skyrim_flags_2 = numeric(target.get_field("Shader Flags 2")).unwrap_or(0);
            target.set_field("Name", NifValue::String(material_name));
            target.fields.shift_remove("Shader Flags 1:SK");
            target.fields.shift_remove("Shader Flags 2:SK");
            target.fields.insert(
                "Shader Flags 1:FO4".to_string(),
                NifValue::UInt(skyrim_flags_1 & (FO4_FLAGS_1_STATIC_MASK | if skin_tint { SLSF1_SKIN_TINT } else { 0 })),
            );
            target.fields.insert(
                "Shader Flags 2:FO4".to_string(),
                NifValue::UInt(skyrim_flags_2 & FO4_FLAGS_2_STATIC_MASK),
            );
            // A skinned-MSN shader must stay off Own_Emit: FO4 has no such permutation and never draws it.
            if extension == "bgsm" && !skinned_msn {
                crate::convert_file::apply_external_bgsm_shader_baseline(target);
            }
        }
        if write {
            result.emitted.push(output_path);
        }
    }
    lit_transparency::drop_blend_from_lit_shapes(nif, &blend_dropped);
    if converted_effects {
        lit_transparency::remove_orphaned_texture_sets(nif);
    }
    Ok(result)
}

/// The lighting shader of each alternate texture's shape, made the shape's own. A shader that turns
/// into a BGEM keeps its sidecar: an MSWP here swaps BGSMs, and a copy's sidecar name is unreserved.
fn swapped_shaders<'a>(nif: &mut NifFile, source_path: &Path, targets: &[SwapTarget<'a>]) -> std::collections::HashMap<usize, Vec<&'a MaterialSwap>> {
    let shapes = material_swaps::target_shapes(nif, targets);
    let mut swaps = std::collections::HashMap::new();
    for &(shape, swap) in &shapes {
        let lit = material_swaps::shader_of(&nif.blocks[shape]).is_some_and(|id| {
            let shader = &nif.blocks[id];
            shader.type_name == "BSLightingShaderProperty" && lit_effect_material(nif, shader, id, linked_alpha_settings(nif, id), &|diffuse| source_texture_file(source_path, diffuse)).is_none()
        });
        if lit && let Some(shader) = material_swaps::own_shader(nif, shape, swap, &shapes) {
            swaps.entry(shader).or_insert_with(Vec::new).push(swap);
        }
    }
    swaps
}

// FO4's Shaders011.fxp has skinned model-space-normal techniques only as T|Sk|Msn (+Aam) and the FaceGen face;
// Skyrim skin asks for permutations that do not exist, so the engine never draws the body. Reduce the shader to
// that technique.
fn reduce_to_skinned_msn_technique(nif: &mut NifFile, shader_id: usize) {
    let shader = &mut nif.blocks[shader_id];
    let facegen = numeric(shader.get_field("Shader Type")) == Some(SHADER_TYPE_FACEGEN);
    let mut cleared_1 = SLSF1_VERTEX_ALPHA;
    if !facegen {
        shader.set_field("Shader Type", NifValue::UInt(0));
        shader.fields.shift_remove("Skin Tint Color");
        shader.fields.shift_remove("Skin Tint Alpha");
        cleared_1 |= SLSF1_OWN_EMIT | SLSF1_EXTERNAL_EMIT;
    }
    strip_skin_permutations(nif, shader_id, cleared_1);
}

/// FO4 can only tint skin through a tangent-space map. A Skyrim skin shape whose model-space map has one
/// (`skin_textures`, baked by the NIF stage from the naked body) takes it and keeps the Skin Tint technique, so the
/// actor's skin tone reaches the arms and legs an armor shows.
fn keep_skin_tint(nif: &mut NifFile, shader_id: usize, skin_textures: &HashMap<String, String>) -> bool {
    let shader = &nif.blocks[shader_id];
    if numeric(shader.get_field("Shader Type")) != Some(SHADER_TYPE_SKIN_TINT) {
        return false;
    }
    let textures = shader_texture_paths(nif, shader);
    let baked = |slot: usize| skin_textures.get(&texture(&textures, slot).to_ascii_lowercase()).cloned();
    let (Some(normal), Some(set)) = (baked(1), block_ref(shader.get_field("Texture Set"))) else {
        return false;
    };
    let diffuse = baked(0);
    if let Some(NifValue::Array(slots)) = nif.blocks[set].fields.get_mut("Textures") {
        for (slot, path) in [(0, diffuse), (1, Some(normal))] {
            if let (Some(entry), Some(path)) = (slots.get_mut(slot), path) {
                *entry = NifValue::String(path);
            }
        }
    }
    strip_skin_permutations(nif, shader_id, SLSF1_VERTEX_ALPHA | SLSF1_OWN_EMIT | SLSF1_EXTERNAL_EMIT | SLSF1_MODEL_SPACE_NORMALS);
    let shader = &mut nif.blocks[shader_id];
    let flags_1 = numeric(shader.get_field("Shader Flags 1")).unwrap_or(0);
    crate::convert_file::apply_fo4_skin_tint(&mut shader.fields, flags_1);
    true
}

fn strip_skin_permutations(nif: &mut NifFile, shader_id: usize, cleared_1: u64) {
    let shader = &mut nif.blocks[shader_id];
    let flags_1 = numeric(shader.get_field("Shader Flags 1")).unwrap_or(0);
    let flags_2 = numeric(shader.get_field("Shader Flags 2")).unwrap_or(0);
    shader.set_field("Shader Flags 1", NifValue::UInt(flags_1 & !cleared_1));
    shader.set_field(
        "Shader Flags 2",
        NifValue::UInt(flags_2 & !(SLSF2_VERTEX_COLORS | SLSF2_GLOW_MAP)),
    );
    for block in &mut nif.blocks {
        if is_geometry(block) && block_ref(block.get_field("Shader Property")) == Some(shader_id) {
            crate::skin::pack::strip_vertex_colors(block);
        }
    }
}

fn is_geometry(block: &NifBlock) -> bool {
    matches!(
        block.type_name.as_str(),
        "BSTriShape" | "BSSubIndexTriShape"
    )
}

fn shape_is_skinned(block: &NifBlock) -> bool {
    for field in ["Skin", "Skin Instance"] {
        if block
            .get_field(field)
            .is_some_and(|value| value.as_i64() >= 0)
        {
            return true;
        }
    }
    block
        .get_field("Vertex Desc")
        .is_some_and(|value| ((value.as_i64() >> 44) & VF_SKINNED) != 0)
}

fn array_len(value: Option<&NifValue>) -> usize {
    match value {
        Some(NifValue::Array(values)) => values.len(),
        _ => 0,
    }
}

fn remove_bare_field(block: &mut NifBlock, name: &str) {
    let keys = block
        .fields
        .keys()
        .filter(|key| key.split(':').next() == Some(name))
        .cloned()
        .collect::<Vec<_>>();
    for key in keys {
        block.fields.shift_remove(&key);
    }
}

fn shader_texture_paths(nif: &NifFile, shader: &NifBlock) -> Vec<String> {
    let Some(texture_set_id) = shader
        .get_field("Texture Set")
        .map(NifValue::as_i64)
        .filter(|id| *id >= 0)
        .map(|id| id as usize)
    else {
        return Vec::new();
    };
    let Some(NifValue::Array(values)) = nif
        .get_block(texture_set_id)
        .and_then(|block| block.get_field("Textures"))
    else {
        return Vec::new();
    };
    values
        .iter()
        .map(|value| match value {
            NifValue::String(path) => normalize_texture(path),
            _ => String::new(),
        })
        .collect()
}

/// FO4 draws no blended lit non-decal shape, and dropping the blend fills the texture's holes (the lashes on a Skyrim eye
/// become opaque black strips): test the same alpha instead.
fn blend_to_alpha_test(nif: &mut NifFile, shader_id: usize, settings: &mut AlphaSettings) {
    let alpha_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|shape| is_geometry(shape) && block_ref(shape.get_field("Shader Property")) == Some(shader_id))
        .filter_map(|shape| linked_property_id(nif, shape, "Alpha Property", &["NiAlphaProperty"]))
        .collect();
    for alpha_id in alpha_ids {
        lit_transparency::blend_to_alpha_test(&mut nif.blocks[alpha_id]);
    }
    *settings = AlphaSettings { blend: false, test: true, threshold: DEFAULT_ALPHA_THRESHOLD, ..*settings };
}

pub(crate) fn linked_alpha_settings(nif: &NifFile, shader_id: usize) -> Option<AlphaSettings> {
    // Particle systems carry their own shader and alpha links. FO4 rebuilds every NiAlphaProperty from the material,
    // so a particle material without the blend draws the flame opaque or not at all.
    nif.blocks
        .iter()
        .filter(|block| {
            is_geometry(block)
                || matches!(block.type_name.as_str(), "NiParticleSystem" | "BSStripParticleSystem")
        })
        .filter(|shape| {
            linked_property_id(
                nif,
                shape,
                "Shader Property",
                &["BSLightingShaderProperty", "BSEffectShaderProperty"],
            ) == Some(shader_id)
        })
        .find_map(|shape| {
            let alpha_id = linked_property_id(nif, shape, "Alpha Property", &["NiAlphaProperty"])?;
            let alpha = nif.get_block(alpha_id)?;
            let flags = numeric(alpha.get_field("Flags")).unwrap_or(DEFAULT_NI_ALPHA_FLAGS);
            Some(AlphaSettings {
                blend: flags & NI_ALPHA_BLEND != 0,
                source_blend_mode: ((flags >> 1) & 0xF) as u32,
                destination_blend_mode: ((flags >> 5) & 0xF) as u32,
                test: flags & NI_ALPHA_TEST != 0,
                threshold: numeric(alpha.get_field("Threshold"))
                    .and_then(|value| u8::try_from(value).ok())
                    .unwrap_or(DEFAULT_ALPHA_THRESHOLD),
            })
        })
}

fn linked_property_id(
    nif: &NifFile,
    shape: &NifBlock,
    direct_field: &str,
    property_types: &[&str],
) -> Option<usize> {
    let has_type = |id: usize| {
        nif.get_block(id)
            .is_some_and(|block| property_types.contains(&block.type_name.as_str()))
    };
    if let Some(id) = block_ref(shape.get_field(direct_field)).filter(|id| has_type(*id)) {
        return Some(id);
    }
    let Some(NifValue::Array(properties)) = shape.get_field("Properties") else {
        return None;
    };
    properties
        .iter()
        .filter_map(|property| block_ref(Some(property)))
        .find(|id| has_type(*id))
}

fn block_ref(value: Option<&NifValue>) -> Option<usize> {
    numeric(value).and_then(|value| usize::try_from(value).ok())
}

fn source_texture_file(nif_source: &Path, texture: &str) -> Option<PathBuf> {
    lit_transparency::source_data_root(nif_source).map(|root| root.join("textures").join(texture))
}

/// The blend of a lit shader that FO4's lit path cannot draw. Face, skin, hair and eye shaders (types 4, 5, 6, 16) and
/// model-space skin keep their lit technique.
fn undrawable_blend(nif: &NifFile, shader: &NifBlock, alpha: Option<AlphaSettings>) -> Option<(u32, u32)> {
    if shader.type_name != "BSLightingShaderProperty"
        || matches!(numeric(shader.get_field("Shader Type")), Some(4 | 5 | 6 | 16))
    {
        return None;
    }
    let flags_1 = numeric(shader.get_field("Shader Flags 1")).unwrap_or(0);
    let flags_2 = numeric(shader.get_field("Shader Flags 2")).unwrap_or(0);
    if flags_1 & SLSF1_MODEL_SPACE_NORMALS != 0 || flags_2 & SLSF2_TREE_ANIM != 0 {
        return None;
    }
    let alpha = alpha?;
    lit_transparency::effect_blend(alpha.blend.then_some((alpha.source_blend_mode, alpha.destination_blend_mode)), alpha.test, flags_1)
        .filter(|blend| !lit_transparency::controllers_need_lit(nif, shader, *blend))
}

/// Whether a shader `lit_effect_material` keeps lit needs an alpha test in place of its blend.
pub(crate) fn lit_shape_has_holes(
    nif: &NifFile,
    shader: &NifBlock,
    shader_id: usize,
    alpha: Option<AlphaSettings>,
    diffuse_file: &dyn Fn(&str) -> Option<PathBuf>,
) -> bool {
    undrawable_blend(nif, shader, alpha).is_some()
        && lit_transparency::has_holes(diffuse_file(&texture(&shader_texture_paths(nif, shader), 0)).as_deref(), &lit_transparency::shape_surface(nif, shader_id))
}

pub(crate) fn lit_effect_material(
    nif: &NifFile,
    shader: &NifBlock,
    shader_id: usize,
    alpha: Option<AlphaSettings>,
    diffuse_file: &dyn Fn(&str) -> Option<PathBuf>,
) -> Option<(bgem::BgemData, u64, u64)> {
    let blend = undrawable_blend(nif, shader, alpha)?;
    let flags_1 = numeric(shader.get_field("Shader Flags 1")).unwrap_or(0);
    let flags_2 = numeric(shader.get_field("Shader Flags 2")).unwrap_or(0);
    let textures = shader_texture_paths(nif, shader);
    let diffuse = texture(&textures, 0);
    let vertex_alpha = lit_transparency::shape_has_vertex_alpha(nif, shader_id, flags_1);
    let opacity = float(shader.get_field("Alpha")).unwrap_or(1.0);
    if !lit_transparency::shows_through(blend, opacity, diffuse_file(&diffuse).as_deref(), vertex_alpha, &lit_transparency::shape_surface(nif, shader_id)) {
        return None;
    }
    let normal = texture(&textures, 1);
    let emission = (flags_1 & SLSF1_OWN_EMIT != 0 || flags_2 & SLSF2_GLOW_MAP != 0)
        .then(|| (color3(shader.get_field("Emissive Color")).unwrap_or([1.0; 3]), float(shader.get_field("Emissive Multiple")).unwrap_or(1.0)));
    let uv_offset = tex_coord(shader.get_field("UV Offset")).unwrap_or([0.0, 0.0]);
    let uv_scale = tex_coord(shader.get_field("UV Scale")).unwrap_or([1.0, 1.0]);
    let clamp_mode = numeric(shader.get_field("Texture Clamp Mode")).unwrap_or(3);
    let material = lit_transparency::effect_material(&lit_transparency::LitEffectInput {
        env_map: (flags_1 & SLSF1_ENVIRONMENT_MAPPING != 0)
            .then(|| nonempty(texture(&textures, 4)).map(|env| (env, float(shader.get_field("Environment Map Scale")).unwrap_or(1.0))))
            .flatten(),
        env_mask: smooth_spec_path(&normal),
        diffuse,
        normal,
        blend,
        alpha: opacity,
        two_sided: flags_2 & SLSF2_DOUBLE_SIDED != 0,
        tile_u: clamp_mode & 2 != 0,
        tile_v: clamp_mode & 1 != 0,
        uv: [uv_offset[0], uv_offset[1], uv_scale[0], uv_scale[1]],
        emission,
    });
    Some((material, flags_1, flags_2))
}

fn lighting_material(
    shader: &NifBlock,
    textures: &[String],
    alpha: Option<AlphaSettings>,
) -> bgsm::BgsmData {
    let flags_1 = numeric(shader.get_field("Shader Flags 1")).unwrap_or(0);
    let flags_2 = numeric(shader.get_field("Shader Flags 2")).unwrap_or(0);
    let mut header = fo4_material_header(flags_1, flags_2, shader, alpha);
    header.signature = bgsm::BGSM_SIGNATURE;
    if flags_1 & SLSF1_ANY_DECAL == 0 {
        header.alpha_blend_mode0 = 0;
    }
    header.non_occluder = see_through(&header);
    let mut material = bgsm::BgsmData {
        header,
        DiffuseTexture: texture(textures, 0),
        NormalTexture: texture(textures, 1),
        SpecularEnabled: flags_1 & SLSF1_SPECULAR != 0,
        SpecularColor: [1.0; 3],
        SpecularMult: skyrim_specular_mult_for_fo4(
            float(shader.get_field("Specular Strength")).unwrap_or(1.0),
            color3(shader.get_field("Specular Color")).unwrap_or([1.0; 3]),
            float(shader.get_field("Glossiness")).unwrap_or(80.0),
        ),
        Smoothness: materials_native::texture_convert::legacy_specular_exponent_to_fo4_material_smoothness(
            float(shader.get_field("Glossiness")).unwrap_or(80.0),
        ),
        FresnelPower: 5.0,
        WetnessControlSpecScale: -1.0,
        WetnessControlSpecPowerScale: -1.0,
        WetnessControlSpecMinvar: -1.0,
        WetnessControlEnvMapScale: Some(-1.0),
        WetnessControlFresnelPower: -1.0,
        WetnessControlMetalness: -1.0,
        EmitEnabled: flags_1 & SLSF1_OWN_EMIT != 0 || flags_2 & SLSF2_GLOW_MAP != 0,
        EmittanceColor: color3(shader.get_field("Emissive Color")),
        EmittanceMult: float(shader.get_field("Emissive Multiple")).unwrap_or(1.0),
        ModelSpaceNormals: flags_1 & SLSF1_MODEL_SPACE_NORMALS != 0,
        ExternalEmittance: flags_1 & SLSF1_EXTERNAL_EMIT != 0,
        ReceiveShadows: flags_1 & SLSF1_RECEIVE_SHADOWS != 0,
        CastShadows: true,
        AssumeShadowmask: flags_2 & SLSF2_ASSUME_SHADOWMASK != 0,
        Glowmap: flags_2 & SLSF2_GLOW_MAP != 0,
        AnisoLighting: flags_2 & SLSF2_ANISOTROPIC_LIGHTING != 0,
        Tree: flags_2 & SLSF2_TREE_ANIM != 0,
        GrayscaleToPaletteScale: 1.0,
        BackLighting: Some(flags_2 & SLSF2_BACK_LIGHTING != 0),
        BackLightPower: Some(if flags_2 & SLSF2_BACK_LIGHTING != 0 {
            float(shader.get_field("Lighting Effect 2")).unwrap_or(2.0)
        } else {
            0.0
        }),
        ..bgsm::BgsmData::default()
    };
    // Model-space-normal and skin shaders keep specular in slot 7 (`_s`), not in the normal's alpha.
    let skin = numeric(shader.get_field("Shader Type")) == Some(SHADER_TYPE_SKIN_TINT);
    material.SmoothSpecTexture = match texture(textures, 7) {
        spec if (material.ModelSpaceNormals || skin) && !spec.is_empty() => spec,
        _ => smooth_spec_path(&material.NormalTexture),
    };
    let detail = texture(textures, 2);
    if material.Glowmap || material.EmitEnabled {
        material.GlowTexture = nonempty(detail);
    } else if flags_1 & (SLSF1_GREYSCALE_COLOR | SLSF1_GREYSCALE_ALPHA) != 0 {
        material.GreyscaleTexture = detail;
    }
    if flags_1 & SLSF1_ENVIRONMENT_MAPPING != 0 {
        material.header.env_mapping = Some(true);
        material.EnvmapTexture = nonempty(texture(textures, 4));
    }
    material
}

/// Skyrim adds the glow (emissive color x multiple x glow map) to the light and multiplies the sum by the surface, in
/// gamma space. FO4 adds the glow on top of the lit surface, in linear space: carried over as is, it comes out 5-100x
/// too strong, and flat where no glow map breaks it up. The multiple keeps its value, since controllers animate it.
fn fit_emission(material: &mut bgsm::BgsmData, shader: &NifBlock, source_path: &Path) {
    let Some(color) = material.EmittanceColor.filter(|color| material.EmitEnabled && color.iter().any(|c| *c > 0.0)) else {
        return;
    };
    let shader_type = numeric(shader.get_field("Shader Type"));
    let surface = if material.Glowmap {
        mean_surface_color(source_path, &material.DiffuseTexture, material.GlowTexture.as_deref())
    } else if material.ModelSpaceNormals || material.Tree || matches!(shader_type, Some(SHADER_TYPE_FACEGEN | SHADER_TYPE_SKIN_TINT | SHADER_TYPE_HAIR_TINT)) {
        // FO4 has no glow-mapped permutation of these, and never draws a shape that asks for one.
        mean_surface_color(source_path, &material.DiffuseTexture, None)
    } else {
        material.Glowmap = true;
        material.GlowTexture = nonempty(material.DiffuseTexture.clone());
        None
    }
    .unwrap_or([1.0; 3]);
    let gain = material.EmittanceMult.max(1.0).powf(SKYRIM_GAMMA - 1.0);
    let linear = color.map(|c| c.max(0.0).powf(SKYRIM_GAMMA));
    if material.ExternalEmittance {
        // The placed object's light or weather supplies the color, so only the multiple can carry the surface.
        material.EmittanceColor = Some(linear);
        material.EmittanceMult *= gain * (0.2126 * surface[0] + 0.7152 * surface[1] + 0.0722 * surface[2]);
    } else {
        material.EmittanceColor = Some(std::array::from_fn(|i| linear[i] * surface[i] * gain));
    }
}

/// Mean linear color of a source diffuse texture, weighted by how bright `glow` is there.
fn mean_surface_color(source_path: &Path, diffuse: &str, glow: Option<&str>) -> Option<[f32; 3]> {
    static MEANS: LazyLock<Mutex<HashMap<(PathBuf, Option<PathBuf>), Option<[f32; 3]>>>> = LazyLock::new(Default::default);
    let key = (source_texture(source_path, diffuse)?, glow.and_then(|glow| source_texture(source_path, glow)));
    if let Some(mean) = MEANS.lock().unwrap().get(&key) {
        return *mean;
    }
    let mean = (|| {
        const GRID: usize = 64;
        let linear = |image: &directxtex_native::DdsRgbaImage, x: usize, y: usize| -> [f32; 3] {
            let (width, height) = (image.width as usize, image.height as usize);
            let at = (y * height / GRID * width + x * width / GRID) * 4;
            std::array::from_fn(|i| (f32::from(image.rgba[at + i]) / 255.0).powf(SKYRIM_GAMMA))
        };
        let surface = directxtex_native::read_dds_rgba_image(&key.0).ok()?;
        let glow = key.1.as_deref().and_then(|path| directxtex_native::read_dds_rgba_image(path).ok());
        let (mut sum, mut total) = ([0.0f32; 3], 0.0f32);
        for (x, y) in (0..GRID * GRID).map(|i| (i % GRID, i / GRID)) {
            let weight = glow.as_ref().map_or(1.0, |glow| linear(glow, x, y).iter().sum());
            let color = linear(&surface, x, y);
            sum = std::array::from_fn(|i| sum[i] + color[i] * weight);
            total += weight;
        }
        (total > 0.0).then(|| sum.map(|channel| channel / total))
    })();
    MEANS.lock().unwrap().insert(key, mean);
    mean
}

/// A material's texture path in the source tree `source_path` belongs to, with or without its output namespace.
fn source_texture(source_path: &Path, texture: &str) -> Option<PathBuf> {
    let root = lit_transparency::source_data_root(source_path)?.join("textures");
    [Some(texture), texture.split_once('/').map(|(_, rest)| rest)].into_iter().flatten().map(|path| root.join(path)).find(|path| source_vfs::is_file(path))
}

/// Skyrim tints hair as diffuse x Hair Tint Color; FO4 colors hair from the NPC's HCLF palette row, looked up by a
/// greyscale diffuse (the copy `convert_face` publishes).
fn use_hair_palette(material: &mut bgsm::BgsmData) {
    if material.DiffuseTexture.is_empty() {
        return;
    }
    material.header.grayscale_to_palette_color = true;
    material.GreyscaleTexture = FO4_HAIR_PALETTE_TEXTURE.to_string();
    material.DiffuseTexture = format!("{SKYRIM_HEAD_PART_NAMESPACE}/HeadParts/{}", material.DiffuseTexture);
}

/// Skyrim lights specular as strength x colour x pow(N.H, Glossiness), unnormalised. FO4 lights `_s.R` x Specular
/// Mult with a normalised lobe whose peak is (n+2)/40, untinted by the colour, so carried over a glossy coat comes
/// out 2-8x brighter and white. The lobe width stays; the colour's luminance and the normalisation fold into the multiplier.
fn skyrim_specular_mult_for_fo4(strength: f32, color: [f32; 3], glossiness: f32) -> f32 {
    let luminance = 0.2126 * color[0] + 0.7152 * color[1] + 0.0722 * color[2];
    // shortcut: capped at 1 so low-gloss sources (n < 38) never get brighter than authored; exact energy
    // match would raise them, revisit if converted matte Skyrim surfaces read too dull.
    let normalisation = (40.0 / (glossiness.max(2.0) + 2.0)).min(1.0);
    strength * luminance * normalisation
}

/// Derives the FO4 `_s` path from the normal's path: the texture conversion folds Skyrim's normal-alpha gloss and
/// `_em` mask into `<normal base>_s.dds`, keyed off the `_n` in the stem. A normal without `_n` yields no `_s`, so
/// the slot is not left pointing at a file nothing writes.
fn smooth_spec_path(normal: &str) -> String {
    // FO4 ships this eye atlas without an `_s`; its own eye materials read the mask.
    if normal.eq_ignore_ascii_case("actors/character/eyes/EyeBrown_n.dds") {
        return "actors/character/eyes/eyeenvironmentmask_m.dds".to_string();
    }
    let path = Path::new(normal);
    let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
        return String::new();
    };
    let Some(index) = stem.to_ascii_lowercase().rfind("_n") else {
        return String::new();
    };
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{value}"))
        .unwrap_or_default();
    let parent = normal[..normal.len() - stem.len() - extension.len()].to_string();
    format!("{parent}{}_s{extension}", &stem[..index])
}

fn effect_material(shader: &NifBlock, alpha: Option<AlphaSettings>) -> bgem::BgemData {
    let flags_1 = numeric(shader.get_field("Shader Flags 1")).unwrap_or(0);
    let flags_2 = numeric(shader.get_field("Shader Flags 2")).unwrap_or(0);
    let mut header = fo4_material_header(flags_1, flags_2, shader, alpha);
    header.signature = bgem::BGEM_SIGNATURE;
    header.non_occluder = see_through(&header);
    let base_color = color4(shader.get_field("Base Color")).unwrap_or([1.0; 4]);
    // An effect's opacity; FO4 reads it here, not from the shader. Skyrim hides helper shapes with 0.
    header.alpha = base_color[3];
    bgem::BgemData {
        header,
        BaseTexture: string(shader.get_field("Source Texture"))
            .map(normalize_texture)
            .unwrap_or_default(),
        GrayscaleTexture: string(shader.get_field("Greyscale Texture"))
            .map(normalize_texture)
            .unwrap_or_default(),
        BloodEnabled: false,
        EffectLightingEnabled: flags_2 & (1 << 30) != 0,
        FalloffEnabled: flags_1 & (1 << 6) != 0,
        FalloffColorEnabled: false,
        GrayscaleToPaletteAlpha: flags_1 & SLSF1_GREYSCALE_ALPHA != 0,
        SoftEnabled: flags_1 & (1 << 30) != 0,
        BaseColor: [base_color[0], base_color[1], base_color[2]],
        BaseColorScale: float(shader.get_field("Base Color Scale")).unwrap_or(1.0),
        FalloffStartAngle: float(shader.get_field("Falloff Start Angle")).unwrap_or(1.0),
        FalloffStopAngle: float(shader.get_field("Falloff Stop Angle")).unwrap_or(1.0),
        FalloffStartOpacity: float(shader.get_field("Falloff Start Opacity")).unwrap_or(1.0),
        FalloffStopOpacity: float(shader.get_field("Falloff Stop Opacity")).unwrap_or(1.0),
        LightingInfluence: numeric(shader.get_field("Lighting Influence")).unwrap_or(255) as f32
            / 255.0,
        EnvmapMinLOD: numeric(shader.get_field("Env Map Min LOD")).unwrap_or(0) as u8,
        SoftDepth: float(shader.get_field("Soft Falloff Depth")).unwrap_or(100.0),
        ..bgem::BgemData::default()
    }
}

/// FO4's previs only reads NonOccluder: a cutout or blended surface without it seals off what is behind it.
fn see_through(header: &BaseHeader) -> bool {
    header.alpha_test || header.alpha_blend_mode0 != 0
}

fn fo4_material_header(
    flags_1: u64,
    flags_2: u64,
    shader: &NifBlock,
    alpha: Option<AlphaSettings>,
) -> BaseHeader {
    let uv_offset = tex_coord(shader.get_field("UV Offset")).unwrap_or([0.0, 0.0]);
    let uv_scale = tex_coord(shader.get_field("UV Scale")).unwrap_or([1.0, 1.0]);
    let clamp_mode = numeric(shader.get_field("Texture Clamp Mode")).unwrap_or(3);
    BaseHeader {
        signature: 0,
        version: 2,
        tile_u: clamp_mode & 2 != 0,
        tile_v: clamp_mode & 1 != 0,
        u_offset: uv_offset[0],
        v_offset: uv_offset[1],
        u_scale: uv_scale[0],
        v_scale: uv_scale[1],
        alpha: float(shader.get_field("Alpha")).unwrap_or(1.0),
        alpha_blend_mode0: alpha.is_some_and(|settings| settings.blend) as u8,
        alpha_blend_mode1: alpha.map_or(6, |settings| settings.source_blend_mode),
        alpha_blend_mode2: alpha.map_or(7, |settings| settings.destination_blend_mode),
        alpha_test_ref: alpha.map_or(DEFAULT_ALPHA_THRESHOLD, |settings| settings.threshold),
        alpha_test: alpha.is_some_and(|settings| settings.test),
        zbuffer_write: flags_2 & SLSF2_ZBUFFER_WRITE != 0,
        zbuffer_test: flags_1 & SLSF1_ZBUFFER_TEST != 0,
        ssr: false,
        wet_ssr: false,
        decal: flags_1 & (1 << 26) != 0,
        two_sided: flags_2 & SLSF2_DOUBLE_SIDED != 0,
        decal_nofade: false,
        non_occluder: false,
        refraction: flags_1 & (1 << 15) != 0,
        refraction_falloff: false,
        refraction_power: float(shader.get_field("Refraction Strength")).unwrap_or(0.0),
        env_mapping: Some(flags_1 & SLSF1_ENVIRONMENT_MAPPING != 0),
        env_mapping_mask_scale: Some(
            float(shader.get_field("Environment Map Scale")).unwrap_or(1.0),
        ),
        depth_bias: Some(false),
        grayscale_to_palette_color: flags_1 & SLSF1_GREYSCALE_COLOR != 0,
        mask_writes: Some(if flags_2 & SLSF2_PREMULT_ALPHA != 0 {
            1
        } else {
            0
        }),
    }
}

fn material_output_path(
    output_root: &Path,
    source_path: &Path,
    name: impl std::fmt::Display,
    extension: &str,
) -> PathBuf {
    let components = source_path.components().collect::<Vec<_>>();
    let mesh_index = components.iter().rposition(|component| match component {
        Component::Normal(value) => value.to_string_lossy().eq_ignore_ascii_case("meshes"),
        _ => false,
    });
    let relative = mesh_index
        .map(|index| components[index + 1..].iter().collect::<PathBuf>())
        .unwrap_or_else(|| {
            source_path
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("skyrim_static.nif"))
        });
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    let stem = relative
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("skyrim_static");
    output_root
        .join(parent)
        .join(format!("{stem}_{name}.{extension}"))
}

fn material_game_path(path: &Path) -> String {
    let components = path.components().collect::<Vec<_>>();
    let material_index = components.iter().rposition(|component| match component {
        Component::Normal(value) => value.to_string_lossy().eq_ignore_ascii_case("materials"),
        _ => false,
    });
    let relative = material_index
        .map(|index| components[index..].iter().collect::<PathBuf>())
        .unwrap_or_else(|| {
            PathBuf::from("Materials").join(
                path.file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("skyrim_static.bgsm")),
            )
        });
    relative.to_string_lossy().replace('/', "\\")
}

fn normalize_texture(path: &str) -> String {
    let normalized = path
        .trim_end_matches('\0')
        .trim()
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_string();
    if normalized
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("textures/"))
    {
        normalized[9..].to_string()
    } else {
        normalized
    }
}

fn texture(textures: &[String], index: usize) -> String {
    textures.get(index).cloned().unwrap_or_default()
}

fn nonempty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn numeric(value: Option<&NifValue>) -> Option<u64> {
    match value {
        Some(NifValue::UInt(value)) => Some(*value),
        Some(NifValue::Int(value)) if *value >= 0 => Some(*value as u64),
        Some(NifValue::Ref(value)) if *value >= 0 => Some(*value as u64),
        _ => None,
    }
}

fn float(value: Option<&NifValue>) -> Option<f32> {
    match value {
        Some(NifValue::Float(value)) => Some(*value as f32),
        Some(NifValue::Int(value)) => Some(*value as f32),
        Some(NifValue::UInt(value)) => Some(*value as f32),
        _ => None,
    }
}

fn string(value: Option<&NifValue>) -> Option<&str> {
    match value {
        Some(NifValue::String(value)) => Some(value),
        _ => None,
    }
}

fn color3(value: Option<&NifValue>) -> Option<[f32; 3]> {
    match value {
        Some(NifValue::Color3(value)) => Some(*value),
        Some(NifValue::Struct(fields)) => Some([
            float(fields.get("r"))?,
            float(fields.get("g"))?,
            float(fields.get("b"))?,
        ]),
        _ => None,
    }
}

fn color4(value: Option<&NifValue>) -> Option<[f32; 4]> {
    match value {
        Some(NifValue::Color4(value)) => Some(*value),
        Some(NifValue::Struct(fields)) => Some([
            float(fields.get("r"))?,
            float(fields.get("g"))?,
            float(fields.get("b"))?,
            float(fields.get("a"))?,
        ]),
        _ => None,
    }
}

fn tex_coord(value: Option<&NifValue>) -> Option<[f32; 2]> {
    match value {
        Some(NifValue::Struct(fields)) => Some([float(fields.get("u"))?, float(fields.get("v"))?]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;

    #[test]
    fn effect_opacity_reaches_the_bgem() {
        let mut shader = NifBlock::new(0, "BSEffectShaderProperty");
        assert_eq!(effect_material(&shader, None).header.alpha, 1.0);
        shader.set_field("Base Color", NifValue::Color4([1.0, 0.5, 1.0, 0.0]));
        let hidden = effect_material(&shader, None);
        assert_eq!((hidden.header.alpha, hidden.BaseColor), (0.0, [1.0, 0.5, 1.0]));
    }

    #[test]
    fn glow_carries_the_surface_it_was_multiplied_by() {
        let root = tempfile::tempdir().unwrap();
        let mesh = root.path().join("meshes/plants/cover.nif");
        std::fs::create_dir_all(root.path().join("textures/plants")).unwrap();
        // Left half dark leaves under the glow, right half white and unlit.
        let half = |left: [u8; 4], right: [u8; 4]| (0..64 * 64).flat_map(|i| if i % 64 < 32 { left } else { right }).collect::<Vec<u8>>();
        for (name, pixels) in [("cover.dds", half([128, 128, 128, 255], [255; 4])), ("cover_g.dds", half([255; 4], [0, 0, 0, 255]))] {
            directxtex_native::write_dds_rgba_image(&root.path().join("textures/plants").join(name), 64, 64, &pixels, "R8G8B8A8_UNORM", false).unwrap();
        }
        let material = |flags_2: u64, extra_flags_1: u64, multiple: f32| {
            let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
            shader.set_field("Shader Flags 1:SK", NifValue::UInt(SLSF1_OWN_EMIT | extra_flags_1));
            shader.set_field("Shader Flags 2:SK", NifValue::UInt(flags_2));
            shader.set_field("Emissive Color", NifValue::Color3([1.0, 0.5, 0.0]));
            shader.set_field("Emissive Multiple", NifValue::Float(multiple.into()));
            let mut material = lighting_material(&shader, &["Skyrim/plants/cover.dds".into(), String::new(), "Skyrim/plants/cover_g.dds".into()], None);
            fit_emission(&mut material, &shader, &mesh);
            material
        };
        let close = |a: f32, b: f32| (a - b).abs() < 0.01;
        let dark = 0.5f32.powf(2.2);

        let mapped = material(SLSF2_GLOW_MAP, 0, 2.0);
        let color = mapped.EmittanceColor.unwrap();
        assert!(close(color[0], dark * 2.0f32.powf(1.2)) && close(color[1], dark * dark * 2.0f32.powf(1.2)) && color[2] == 0.0, "{color:?}");
        assert_eq!((mapped.EmittanceMult, mapped.GlowTexture.as_deref()), (2.0, Some("Skyrim/plants/cover_g.dds")));

        let flat = material(0, 0, 0.5);
        assert!(flat.Glowmap && close(flat.EmittanceColor.unwrap()[0], 1.0));
        assert_eq!(flat.GlowTexture.as_deref(), Some("Skyrim/plants/cover.dds"));

        // No glow-mapped permutation exists for these: the mean of the whole surface instead.
        let msn = material(0, SLSF1_MODEL_SPACE_NORMALS, 1.0);
        assert!(!msn.Glowmap && close(msn.EmittanceColor.unwrap()[0], (dark + 1.0) / 2.0));

        let window = material(SLSF2_GLOW_MAP, SLSF1_EXTERNAL_EMIT, 2.0);
        assert!(close(window.EmittanceMult, 2.0f32.powf(2.2) * dark), "{}", window.EmittanceMult);
    }

    #[test]
    fn an_eye_atlas_reads_the_mask_fo4_ships() {
        assert_eq!(smooth_spec_path("actors/character/eyes/EyeBrown_n.dds"), "actors/character/eyes/eyeenvironmentmask_m.dds");
        assert_eq!(smooth_spec_path("actors/character/eyes/EyeNord_n.dds"), "actors/character/eyes/EyeNord_s.dds");
    }

    #[test]
    fn skinned_tree_loads_static_switch_child() {
        let temp = tempfile::tempdir().unwrap();
        let tree_dir = temp.path().join("Landscape").join("Trees");
        std::fs::create_dir_all(&tree_dir).unwrap();
        let source_path = tree_dir.join("TreePineForest01.nif");

        let mut source = NifFile::new("skyrimse");
        source.blocks[0].type_name = "BSTreeNode".to_string();
        let mut skinned_fields = IndexMap::new();
        skinned_fields.insert("Skin".to_string(), NifValue::Ref(0));
        source.add_block("BSTriShape", Some(skinned_fields));
        source.rebuild_header();
        source.save(Some(source_path.clone())).unwrap();

        let fallback_dir = tree_dir.join("switchnodechildren");
        std::fs::create_dir_all(&fallback_dir).unwrap();
        let fallback_path = fallback_dir.join("TreePineForest01_1.nif");
        let mut fallback = NifFile::new("skyrimse");
        fallback.blocks[0].type_name = "BSLeafAnimNode".to_string();
        let mut static_fields = IndexMap::new();
        static_fields.insert("Skin".to_string(), NifValue::Ref(-1));
        fallback.add_block("BSTriShape", Some(static_fields));
        fallback.rebuild_header();
        fallback.save(Some(fallback_path.clone())).unwrap();

        let source = NifFile::load(source_path.clone()).unwrap();
        let (loaded, loaded_path) = load_static_tree_fallback(&source_path, &source)
            .unwrap()
            .expect("static switch child");

        assert_eq!(loaded_path, fallback_path);
        assert_eq!(loaded.blocks[0].type_name, "BSLeafAnimNode");
        assert!(validate_unskinned_geometry(&loaded).is_ok());
    }

    #[test]
    fn static_geometry_retargets_rock_grass_vertex_stream() {
        let mut nif = NifFile::new("skyrimse");
        let mut fields = IndexMap::new();
        fields.insert(
            "Vertex Desc".to_string(),
            NifValue::UInt(0x0003_B000_0765_0408),
        );
        nif.add_block("BSTriShape", Some(fields));

        normalize_static_geometry(&mut nif);

        assert_eq!(
            nif.blocks[1].get_field("Vertex Desc").map(NifValue::as_i64),
            Some(0x0003_B000_0543_0206)
        );
    }

    #[test]
    fn static_geometry_keeps_an_already_fo4_vertex_desc() {
        // skin::convert_static_shape's desc (a skinned-in-source effect shape); narrowing it again overlaps the attributes.
        let fo4_desc = 0x0003_B000_0543_0206;
        let mut nif = NifFile::new("skyrimse");
        let mut fields = IndexMap::new();
        fields.insert("Vertex Desc".to_string(), NifValue::UInt(fo4_desc));
        nif.add_block("BSSubIndexTriShape", Some(fields));

        normalize_static_geometry(&mut nif);

        assert_eq!(nif.blocks[1].get_field("Vertex Desc").map(NifValue::as_i64), Some(fo4_desc as i64));
    }

    #[test]
    fn skyrim_horse_specular_matches_the_fo4_normalised_lobe() {
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field("Shader Flags 1:SK", NifValue::UInt(SLSF1_SPECULAR));
        shader.set_field("Glossiness", NifValue::Float(91.0));
        shader.set_field("Specular Strength", NifValue::Float(3.97));
        shader.set_field("Specular Color", NifValue::Color3([0.137_254_9, 0.333_333_3, 0.482_353_2]));
        let material = lighting_material(&shader, &[], None);
        assert_eq!(material.SpecularColor, [1.0; 3]);
        assert!((material.SpecularMult - 0.5164).abs() < 0.001, "{}", material.SpecularMult);
        assert!(((10.0 * material.Smoothness * material.Smoothness + 1.0).exp2() - 91.0).abs() < 0.001);
        assert!((material.SpecularMult * 93.0 / 40.0 - 3.97 * 0.3024).abs() < 0.002);
        assert!((skyrim_specular_mult_for_fo4(3.97, [0.137, 0.333, 0.482], 306.0) - 0.1559).abs() < 0.001);
        assert_eq!(skyrim_specular_mult_for_fo4(1.0, [1.0; 3], 10.0), 1.0);
    }

    #[test]
    fn lighting_material_maps_skyrim_texture_slots_and_flags() {
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field(
            "Shader Flags 1:SK",
            NifValue::UInt(SLSF1_SPECULAR | SLSF1_OWN_EMIT | SLSF1_CAST_SHADOWS),
        );
        shader.set_field("Glossiness", NifValue::Float(75.0));
        shader.set_field("Lighting Effect 2", NifValue::Float(3.5));
        shader.set_field(
            "Shader Flags 2:SK",
            NifValue::UInt(SLSF2_ZBUFFER_WRITE | SLSF2_GLOW_MAP | SLSF2_BACK_LIGHTING),
        );
        let material = lighting_material(
            &shader,
            &[
                "a_d.dds".into(),
                "a_n.dds".into(),
                "a_g.dds".into(),
                "a_h.dds".into(),
                "a_e.dds".into(),
                "a_em.dds".into(),
                String::new(),
                "a_s.dds".into(),
            ],
            None,
        );
        assert_eq!(material.DiffuseTexture, "a_d.dds");
        assert_eq!(material.NormalTexture, "a_n.dds");
        assert_eq!(material.GlowTexture.as_deref(), Some("a_g.dds"));
        assert_eq!(material.SmoothSpecTexture, "a_s.dds");
        assert_eq!(material.BackLighting, Some(true));
        assert_eq!(material.BackLightPower, Some(3.5));
        assert!(material.DisplacementTexture.is_none());
        assert!(material.Glowmap);
        assert!(material.EmitEnabled);
        assert!(((10.0 * material.Smoothness * material.Smoothness + 1.0).exp2() - 75.0).abs() < 0.0001);
    }

    #[test]
    fn material_headers_preserve_skyrim_clamp_modes_and_uv_transforms() {
        for (mode, tile_u, tile_v) in [
            (0, false, false),
            (1, false, true),
            (2, true, false),
            (3, true, true),
        ] {
            let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
            shader.set_field("Texture Clamp Mode", NifValue::UInt(mode));
            shader.set_field(
                "UV Offset",
                NifValue::Struct(IndexMap::from([
                    ("u".into(), NifValue::Float(0.25)),
                    ("v".into(), NifValue::Float(0.5)),
                ])),
            );
            shader.set_field(
                "UV Scale",
                NifValue::Struct(IndexMap::from([
                    ("u".into(), NifValue::Float(2.0)),
                    ("v".into(), NifValue::Float(3.0)),
                ])),
            );
            let lighting = bgsm::parse(&bgsm::write(&lighting_material(&shader, &[], None))).unwrap();
            shader.type_name = "BSEffectShaderProperty".into();
            let effect = bgem::parse(&bgem::write(&effect_material(&shader, None))).unwrap();
            for header in [&lighting.header, &effect.header] {
                assert_eq!((header.tile_u, header.tile_v), (tile_u, tile_v));
                assert_eq!((header.u_offset, header.v_offset), (0.25, 0.5));
                assert_eq!((header.u_scale, header.v_scale), (2.0, 3.0));
            }
        }
    }

    /// Only the shape the 3D index names gets the MSWP's BGSMs; a same-named shape at another index keeps its sidecar.
    #[test]
    fn alternate_texture_swaps_the_indexed_shape_only() {
        let shape = |name: &str, shader: Option<usize>| -> IndexMap<String, NifValue> {
            let mut fields: IndexMap<String, NifValue> = [("Name".to_string(), NifValue::String(name.into()))].into_iter().collect();
            fields.extend(shader.map(|id| ("Shader Property".to_string(), NifValue::Ref(id as i32))));
            fields
        };
        let mut source = NifFile::new("skyrimse");
        for name in ["Wall", "Trim", "Wall:1"] {
            source.add_block("BSTriShape", Some(shape(name, None)));
        }
        let mut nif = NifFile::new("fo4");
        let textures = [r"textures\architecture\test\wall.dds", r"textures\architecture\test\wall_n.dds"].map(|path| NifValue::String(path.into())).to_vec();
        let set = nif.add_block("BSShaderTextureSet", Some([("Textures".to_string(), NifValue::Array(textures))].into_iter().collect()));
        let shader = nif.add_block("BSLightingShaderProperty", Some([("Texture Set".to_string(), NifValue::Ref(set as i32))].into_iter().collect()));
        let shapes = ["Wall", "Trim", "Wall:1"].map(|name| nif.add_block("BSTriShape", Some(shape(name, Some(shader)))));
        let row = |txst: &str, texture: &str| MaterialSwap {
            model: r"Architecture\Test\Wall.nif".into(),
            shape: "Wall:1".into(),
            original: r"Skyrim\swaps\architecture\test\wall_wall.bgsm".into(),
            replacement: format!(r"Skyrim\swaps\architecture\test\wall_wall_{txst}.bgsm"),
            diffuse: format!(r"Architecture\Test\{texture}.dds"),
            normal: format!(r"Architecture\Test\{texture}_n.dds"),
            smooth_spec: String::new(),
            index: 2,
        };
        let swaps = [row("000810", "WallMoss"), row("000811", "WallSnow")];
        let output = tempfile::tempdir().unwrap();
        let root = output.path().join("materials");
        let targets = material_swaps::swap_targets(&source, &swaps);
        let report = synthesize_fo4_materials(&mut nif, Path::new("Meshes/Architecture/Test/Wall.nif"), &root, &HashMap::new(), &targets).unwrap();

        let material_of = |shape: usize| {
            let id = material_swaps::shader_of(&nif.blocks[shape]).unwrap();
            (id, string(nif.blocks[id].get_field("Name")).unwrap().to_string())
        };
        let (first_shader, first) = material_of(shapes[0]);
        let (swapped_shader, swapped) = material_of(shapes[2]);
        assert_ne!(first_shader, swapped_shader, "the indexed shape got its own shader block");
        assert_eq!(swapped, r"materials\Skyrim\swaps\architecture\test\wall_wall.bgsm");
        assert_eq!(first, format!(r"materials\Architecture\Test\Wall_{shader}.bgsm"), "the same-named shape at index 0 keeps its sidecar");
        assert_eq!(material_of(shapes[1]).1, first);
        let read = |relative: &str| bgsm::parse(&source_vfs::read(root.join(relative)).unwrap()).unwrap();
        let own = read("Skyrim/swaps/architecture/test/wall_wall.bgsm");
        let replacement = read("Skyrim/swaps/architecture/test/wall_wall_000810.bgsm");
        assert_eq!(own.DiffuseTexture.trim_end_matches('\0'), "architecture/test/wall.dds");
        assert_eq!(replacement.DiffuseTexture.trim_end_matches('\0'), "Architecture/Test/WallMoss.dds");
        assert_eq!(replacement.NormalTexture.trim_end_matches('\0'), "Architecture/Test/WallMoss_n.dds");
        assert_eq!(replacement.SmoothSpecTexture.trim_end_matches('\0'), "Architecture/Test/WallMoss_s.dds");
        assert_eq!(read("Skyrim/swaps/architecture/test/wall_wall_000811.bgsm").DiffuseTexture.trim_end_matches('\0'), "Architecture/Test/WallSnow.dds");
        assert_eq!(report.emitted.len(), 4, "the shared shader's sidecar, the own BGSM and both replacements, once each");
    }

    #[test]
    fn synthesized_material_names_keep_source_shader_ids_after_renumbering() {
        let mut nif = NifFile::new("skyrimse");
        let ids = ["NiSkinData", "BSLightingShaderProperty"].map(|type_name| {
            let id = nif.add_block(type_name, None);
            nif.blocks[id] = NifBlock::new(id, type_name);
            id
        });
        let source_shader = ids[1];
        tag_source_shader_ids(&mut nif);
        nif.remove_blocks(&[ids[0]]);
        let added = nif.add_block("BSLightingShaderProperty", None);
        nif.blocks[added] = NifBlock::new(added, "BSLightingShaderProperty");
        assert_eq!(added, source_shader);
        let feet = nif.add_block("BSLightingShaderProperty", None);
        nif.blocks[feet] = NifBlock::new(feet, "BSLightingShaderProperty");
        tag_material_name(&mut nif.blocks[feet], "feet_5".into());

        let output = tempfile::tempdir().unwrap();
        let report =
            synthesize_fo4_materials(&mut nif, Path::new("Meshes/Hair.nif"), output.path(), &HashMap::new(), &[]).unwrap();
        let names = report
            .emitted
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                format!("Hair_{source_shader}.bgsm"),
                format!("Hair_{}.bgsm", source_shader + 1),
                "Hair_feet_5.bgsm".to_string()
            ]
        );
        assert!(nif.blocks.iter().all(|block| block.get_field(MATERIAL_NAME_FIELD).is_none()));
    }

    #[test]
    fn head_part_hair_tint_becomes_fo4_palette_hair() {
        let material_for = |source: &str| {
            let mut nif = NifFile::new("skyrimse");
            let set = nif.add_block("BSShaderTextureSet", None);
            nif.blocks[set] = NifBlock::new(set, "BSShaderTextureSet");
            let slots = [r"textures\actors\character\hair\HairLong.dds", r"textures\actors\character\hair\HairLong_n.dds"];
            nif.blocks[set].set_field("Textures", NifValue::Array(slots.map(|path| NifValue::String(path.into())).to_vec()));
            let shader = nif.add_block("BSLightingShaderProperty", None);
            nif.blocks[shader] = NifBlock::new(shader, "BSLightingShaderProperty");
            nif.blocks[shader].set_field("Shader Type", NifValue::UInt(SHADER_TYPE_HAIR_TINT));
            nif.blocks[shader].set_field("Texture Set", NifValue::Ref(set as i32));
            let output = tempfile::tempdir().unwrap();
            let report = synthesize_fo4_materials(&mut nif, Path::new(source), output.path(), &HashMap::new(), &[]).unwrap();
            bgsm::parse(&source_vfs::read(&report.emitted[0]).unwrap()).unwrap()
        };

        let hair = material_for("Meshes/Actors/Character/Character Assets/Hair/Male/HairMaleNord04.nif");
        assert!(hair.header.grayscale_to_palette_color);
        assert_eq!(hair.GreyscaleTexture.trim_end_matches('\0'), FO4_HAIR_PALETTE_TEXTURE);
        assert_eq!(hair.DiffuseTexture.trim_end_matches('\0'), "Skyrim/HeadParts/actors/character/hair/HairLong.dds");
        assert_eq!(hair.NormalTexture.trim_end_matches('\0'), "actors/character/hair/HairLong_n.dds", "only the diffuse is the palette copy");
        let mane = material_for("Meshes/Actors/Horse/HorseMane.nif");
        assert!(!mane.header.grayscale_to_palette_color, "no palette copy is published outside the head parts");
        assert_eq!(mane.DiffuseTexture.trim_end_matches('\0'), "actors/character/hair/HairLong.dds");
    }

    #[test]
    fn synthesis_does_not_reinterpret_skyrim_flags_as_fo4_render_features() {
        let mut nif = NifFile::new("skyrimse");
        let shader_id = nif.add_block("BSLightingShaderProperty", None);
        nif.blocks[shader_id] = NifBlock::new(shader_id, "BSLightingShaderProperty");
        let shader = &mut nif.blocks[shader_id];
        shader.set_field(
            "Shader Flags 1:SK",
            NifValue::UInt(SLSF1_SPECULAR | SLSF1_ZBUFFER_TEST | (1 << 25)),
        );
        shader.set_field(
            "Shader Flags 2:SK",
            NifValue::UInt(
                SLSF2_ZBUFFER_WRITE | SLSF2_ASSUME_SHADOWMASK | (1 << 15) | (1 << 20)
                    | (1 << 22) | (1 << 25) | (1 << 26) | SLSF2_BACK_LIGHTING | (1 << 31),
            ),
        );
        let output = tempfile::tempdir().unwrap();
        let report =
            synthesize_fo4_materials(&mut nif, Path::new("Meshes/Test.nif"), output.path(), &HashMap::new(), &[]).unwrap();
        let shader = &nif.blocks[shader_id];
        assert_eq!(
            numeric(shader.get_field("Shader Flags 1:FO4")),
            Some(SLSF1_SPECULAR | SLSF1_ZBUFFER_TEST | SLSF1_OWN_EMIT)
        );
        assert_eq!(
            numeric(shader.get_field("Shader Flags 2:FO4")),
            Some(SLSF2_ZBUFFER_WRITE)
        );
        let material = bgsm::parse(&source_vfs::read(&report.emitted[0]).unwrap()).unwrap();
        assert!(!material.EmitEnabled, "the NIF-side baseline must not turn the BGSM's emittance on");
        assert!(material.AssumeShadowmask);
        assert_eq!(material.BackLighting, Some(true));
        assert!(!material.header.alpha_test);
        assert!(!material.Tessellate);
    }

    #[test]
    fn skinned_model_space_skin_reduces_to_an_existing_fo4_technique() {
        let mut nif = NifFile::new("skyrimse");
        let shader_id = nif.add_block("BSLightingShaderProperty", None);
        let shape_id = nif.add_block("BSSubIndexTriShape", None);
        let shader = &mut nif.blocks[shader_id];
        shader.set_field("Shader Type", NifValue::UInt(5));
        shader.set_field("Skin Tint Color", NifValue::Color3([1.0, 1.0, 1.0]));
        shader.set_field(
            "Shader Flags 1",
            NifValue::UInt(SLSF1_SPECULAR | 0x2 | SLSF1_MODEL_SPACE_NORMALS | SLSF1_OWN_EMIT),
        );
        shader.set_field("Shader Flags 2", NifValue::UInt(SLSF2_ZBUFFER_WRITE | SLSF2_VERTEX_COLORS));
        let mut vertex = IndexMap::new();
        vertex.insert("Vertex Colors".to_string(), NifValue::Color4([1.0; 4]));
        let shape = &mut nif.blocks[shape_id];
        shape.set_field("Skin", NifValue::Ref(7));
        shape.set_field("Shader Property", NifValue::Ref(shader_id as i32));
        shape.set_field("Vertex Desc", NifValue::UInt(0x7b00065430209));
        shape.set_field("Vertex Data", NifValue::Array(vec![NifValue::Struct(vertex)]));

        let output = tempfile::tempdir().unwrap();
        let report =
            synthesize_fo4_materials(&mut nif, Path::new("Meshes/Body.nif"), output.path(), &HashMap::new(), &[]).unwrap();

        let shader = &nif.blocks[shader_id];
        assert_eq!(numeric(shader.get_field("Shader Type")), Some(0));
        assert!(shader.get_field("Skin Tint Color").is_none());
        assert_eq!(
            numeric(shader.get_field("Shader Flags 1:FO4")),
            Some(SLSF1_SPECULAR | SLSF1_MODEL_SPACE_NORMALS)
        );
        assert_eq!(numeric(shader.get_field("Shader Flags 2:FO4")), Some(SLSF2_ZBUFFER_WRITE));
        let shape = &nif.blocks[shape_id];
        assert_eq!(numeric(shape.get_field("Vertex Desc")), Some(0x5b00050430208));
        assert!(matches!(
            shape.get_field("Vertex Data"),
            Some(NifValue::Array(v)) if matches!(&v[0], NifValue::Struct(f) if f.is_empty())
        ));
        let material = bgsm::parse(&source_vfs::read(&report.emitted[0]).unwrap()).unwrap();
        assert!(material.ModelSpaceNormals);
        assert!(!material.EmitEnabled && !material.Glowmap && !material.SkinTint);
        assert!(material.GlowTexture.as_deref().unwrap_or("").trim_matches('\0').is_empty());
    }

    #[test]
    fn skin_with_a_baked_tangent_map_keeps_the_skin_tint_technique() {
        let mut nif = NifFile::new("skyrimse");
        let shader_id = nif.add_block("BSLightingShaderProperty", None);
        let shape_id = nif.add_block("BSSubIndexTriShape", None);
        let mut slots = vec![NifValue::String(String::new()); 9];
        slots[0] = NifValue::String(r"textures\actors\character\male\MaleBody_1.dds".into());
        slots[1] = NifValue::String(r"textures\actors\character\male\MaleBody_1_msn.dds".into());
        slots[7] = NifValue::String(r"textures\actors\character\male\MaleBody_1_s.dds".into());
        let mut set = IndexMap::new();
        set.insert("Textures".to_string(), NifValue::Array(slots));
        let set_id = nif.add_block("BSShaderTextureSet", Some(set));
        let shader = &mut nif.blocks[shader_id];
        shader.set_field("Shader Type", NifValue::UInt(5));
        shader.set_field("Texture Set", NifValue::Ref(set_id as i32));
        shader.set_field("Shader Flags 1", NifValue::UInt(SLSF1_SPECULAR | 0x2 | SLSF1_MODEL_SPACE_NORMALS | SLSF1_OWN_EMIT));
        shader.set_field("Shader Flags 2", NifValue::UInt(SLSF2_ZBUFFER_WRITE));
        let shape = &mut nif.blocks[shape_id];
        shape.set_field("Skin", NifValue::Ref(7));
        shape.set_field("Shader Property", NifValue::Ref(shader_id as i32));
        let skin_textures = HashMap::from([
            ("actors/character/male/malebody_1_msn.dds".to_string(), r"textures\actors\character\male\MaleBody_1_n.dds".to_string()),
            ("actors/character/male/malebody_1.dds".to_string(), r"textures\actors\character\male\MaleBody_1_d.dds".to_string()),
        ]);

        let output = tempfile::tempdir().unwrap();
        let report = synthesize_fo4_materials(&mut nif, Path::new("Meshes/Body.nif"), output.path(), &skin_textures, &[]).unwrap();

        let shader = &nif.blocks[shader_id];
        assert_eq!(numeric(shader.get_field("Shader Type")), Some(SHADER_TYPE_SKIN_TINT));
        let fo4_flags = numeric(shader.get_field("Shader Flags 1:FO4")).unwrap();
        assert_ne!(fo4_flags & SLSF1_SKIN_TINT, 0);
        assert_eq!(fo4_flags & (SLSF1_MODEL_SPACE_NORMALS | SLSF1_OWN_EMIT), 0);
        let material = bgsm::parse(&source_vfs::read(&report.emitted[0]).unwrap()).unwrap();
        assert!(material.SkinTint && !material.ModelSpaceNormals && !material.EmitEnabled);
        let path = |path: &str| path.trim_end_matches('\0').to_string();
        assert_eq!(path(&material.DiffuseTexture), "actors/character/male/MaleBody_1_d.dds");
        assert_eq!(path(&material.NormalTexture), "actors/character/male/MaleBody_1_n.dds");
        assert_eq!(path(&material.SmoothSpecTexture), "actors/character/male/MaleBody_1_s.dds");
    }

    #[test]
    fn environment_material_folds_the_mask_into_the_spec_map() {
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field(
            "Shader Flags 1:SK",
            NifValue::UInt(SLSF1_ENVIRONMENT_MAPPING),
        );
        let material = lighting_material(
            &shader,
            &[
                "a_d.dds".into(),
                "a_n.dds".into(),
                String::new(),
                "a_h.dds".into(),
                "a_cube.dds".into(),
                "a_em.dds".into(),
            ],
            None,
        );
        assert_eq!(material.EnvmapTexture.as_deref(), Some("a_cube.dds"));
        // Slot 5 is the environment mask; the texture engine bakes it into the FO4 `_s` red channel, so it must not reach
        // the glow slot.
        assert!(material.GlowTexture.as_deref().unwrap_or("").trim_matches('\0').is_empty());
        assert_eq!(material.SmoothSpecTexture, "a_s.dds");
        assert!(material.header.env_mapping.unwrap_or(false));
        assert!(material.DisplacementTexture.is_none());
        let parsed = bgsm::parse(&bgsm::write(&material)).expect("parse serialized BGSM");
        assert_eq!(
            parsed
                .EnvmapTexture
                .as_deref()
                .map(|value| value.trim_end_matches('\0')),
            Some("a_cube.dds")
        );
        assert_eq!(
            parsed
                .GlowTexture
                .as_deref()
                .map(|value| value.trim_end_matches('\0'))
                .unwrap_or(""),
            ""
        );
    }

    #[test]
    fn blended_lit_shape_with_a_hair_type_stays_lit() {
        let mut nif = NifFile::new("skyrimse");
        let shader = nif.add_block(
            "BSLightingShaderProperty",
            Some(IndexMap::from([("Shader Type".to_string(), NifValue::UInt(6))])),
        );
        let alpha = AlphaSettings { blend: true, test: false, source_blend_mode: 0, destination_blend_mode: 0, threshold: 128 };
        let block = nif.blocks[shader].clone();
        assert!(lit_effect_material(&nif, &block, shader, Some(alpha), &|_| None).is_none());
        nif.blocks[shader].set_field("Shader Type", NifValue::UInt(0));
        let block = nif.blocks[shader].clone();
        assert!(lit_effect_material(&nif, &block, shader, Some(alpha), &|_| None).is_some(), "additive shows without a texture");
    }

    #[test]
    fn tree_tundra_shrub_08_alpha_property_is_propagated_to_bgsm() {
        let mut nif = NifFile::new("skyrimse");
        let shader_id = nif.add_block("BSLightingShaderProperty", None);
        let alpha_id = nif.add_block(
            "NiAlphaProperty",
            Some(IndexMap::from([
                ("Flags".to_string(), NifValue::UInt(4844)),
                ("Threshold".to_string(), NifValue::UInt(180)),
            ])),
        );
        nif.add_block(
            "BSTriShape",
            Some(IndexMap::from([
                (
                    "Shader Property".to_string(),
                    NifValue::Ref(shader_id as i32),
                ),
                ("Alpha Property".to_string(), NifValue::Ref(alpha_id as i32)),
            ])),
        );

        let output = tempfile::tempdir().expect("grass material output");
        let report = synthesize_fo4_materials(
            &mut nif,
            Path::new(r"Meshes\Landscape\Plants\TreeTundraShrub08.nif"),
            output.path(),
            &HashMap::new(),
            &[],
        )
        .expect("synthesize grass BGSM");
        assert_eq!(report.emitted.len(), 1);
        let parsed =
            bgsm::parse(&source_vfs::read(&report.emitted[0]).expect("read synthesized grass BGSM"))
                .expect("parse synthesized grass BGSM");

        assert!(parsed.header.alpha_test);
        assert_eq!(parsed.header.alpha_test_ref, 180);
        assert_eq!(parsed.header.alpha_blend_mode0, 0);
        assert_eq!(parsed.header.alpha_blend_mode1, 6);
        assert_eq!(parsed.header.alpha_blend_mode2, 7);
    }

    #[test]
    fn blended_eye_lashes_become_alpha_tested_not_opaque() {
        let mut nif = NifFile::new("skyrimse");
        let shader_id = nif.add_block(
            "BSLightingShaderProperty",
            Some(IndexMap::from([("Shader Type".to_string(), NifValue::UInt(16))])),
        );
        let alpha_id = nif.add_block(
            "NiAlphaProperty",
            Some(IndexMap::from([("Flags".to_string(), NifValue::UInt(4333)), ("Threshold".to_string(), NifValue::UInt(128))])),
        );
        let shape = nif.add_block(
            "BSTriShape",
            Some(IndexMap::from([
                ("Shader Property".to_string(), NifValue::Ref(shader_id as i32)),
                ("Alpha Property".to_string(), NifValue::Ref(alpha_id as i32)),
            ])),
        );

        let output = tempfile::tempdir().expect("eye material output");
        let report = synthesize_fo4_materials(
            &mut nif,
            Path::new(r"Meshes\Actors\Character\FaceGenData\FaceGeom\Skyrim.esm\00073FBF.nif"),
            output.path(),
            &HashMap::new(),
            &[],
        )
        .expect("synthesize eye BGSM");
        let parsed = bgsm::parse(&source_vfs::read(&report.emitted[0]).expect("read eye BGSM")).expect("parse eye BGSM");
        assert!(parsed.header.alpha_test);

        let alpha = block_ref(nif.blocks[shape].get_field("Alpha Property")).expect("lashes keep their alpha property");
        let flags = numeric(nif.blocks[alpha].get_field("Flags")).unwrap();
        assert_eq!(flags & (NI_ALPHA_BLEND | NI_ALPHA_TEST), NI_ALPHA_TEST);
    }

    #[test]
    fn alpha_blend_reaches_the_bgsm_only_on_decals() {
        let settings = AlphaSettings {
            blend: true,
            source_blend_mode: 6,
            destination_blend_mode: 7,
            test: true,
            threshold: 90,
        };
        let shader = NifBlock::new(0, "BSLightingShaderProperty");
        let material = lighting_material(&shader, &[], Some(settings));
        assert_eq!(material.header.alpha_blend_mode0, 0, "FO4 gives a blended non-decal lit shape no render passes");
        assert!(material.header.alpha_test);
        assert!(material.header.non_occluder, "a cutout never occludes in previs");

        let mut decal = NifBlock::new(0, "BSLightingShaderProperty");
        decal.set_field("Shader Flags 1", NifValue::UInt(1 << 26));
        let material = lighting_material(&decal, &[], Some(settings));
        assert_eq!(material.header.alpha_blend_mode0, 1);
        assert_eq!(material.header.alpha_blend_mode1, 6);
        assert_eq!(material.header.alpha_blend_mode2, 7);
    }
}
