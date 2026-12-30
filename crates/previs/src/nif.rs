//! Direct-previs shape extraction from Fallout 4 NIFs.

use nif_core_native::model::{NifBlock, NifFile, NifValue};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::assets::AssetResolver;
use crate::error::{PrevisError, Result};
use crate::f32ops::{Mat3, Transform, Vec3};
use crate::scene::DirectShape;

const POSITION_PRECISION_MASK: u64 = 0x0040_1000_0000_0000;
const SHAPE_TYPES: [&str; 3] = ["BSTriShape", "BSMeshLODTriShape", "BSSubIndexTriShape"];
const LIGHTING_SHADER: &str = "BSLightingShaderProperty";
const EFFECT_SHADER: &str = "BSEffectShaderProperty";
const ZBUFFER_WRITE_BIT: u64 = 1;

struct ShapeRow {
    shape_id: usize,
    shader_id: Option<usize>,
    parent_ids: Vec<usize>,
    is_root: bool,
}

fn block_type<'a>(nif: &'a NifFile, id: usize) -> &'a str {
    nif.blocks[id].type_name.as_str()
}

/// Preorder walk over Ref/Ptr links from the footer roots, visiting each block once.
fn shape_rows(nif: &NifFile) -> Result<Vec<ShapeRow>> {
    let schema = &*nif_core_native::schema::SCHEMA;
    let mut roots: Vec<usize> = nif
        .header
        .footer_roots
        .iter()
        .filter(|&&root| root >= 0 && (root as usize) < nif.blocks.len())
        .map(|&root| root as usize)
        .collect();
    if roots.is_empty() && !nif.blocks.is_empty() {
        roots.push(0);
    }
    let parents = scene_parents(nif);
    let mut visited = FxHashSet::default();
    let mut rows = Vec::new();

    fn visit(
        nif: &NifFile,
        schema: &nif_core_native::schema::NifSchema,
        id: usize,
        parents: &FxHashMap<usize, usize>,
        root_id: usize,
        visited: &mut FxHashSet<usize>,
        rows: &mut Vec<ShapeRow>,
    ) -> Result<()> {
        if !visited.insert(id) {
            return Ok(());
        }
        let block = &nif.blocks[id];
        let children: Vec<usize> = block
            .get_refs(schema)
            .into_iter()
            .filter(|&r| r >= 0 && (r as usize) < nif.blocks.len())
            .map(|r| r as usize)
            .collect();
        if SHAPE_TYPES.contains(&block.type_name.as_str()) {
            // The hierarchy claims the shape's whole subtree, so a block shared
            // with a later shape (for example a reused shader) is not its child.
            let mut shaders = Vec::new();
            for &child in &children {
                if claim(nif, schema, child, visited) && block_type(nif, child).ends_with("ShaderProperty") {
                    shaders.push(child);
                }
            }
            if shaders.len() > 1 {
                return Err(PrevisError::unsupported(format!(
                    "shape block {id} has more than one shader property"
                )));
            }
            rows.push(ShapeRow {
                shape_id: id,
                shader_id: shaders.first().copied(),
                parent_ids: scene_ancestors(parents, id, root_id),
                is_root: id == root_id,
            });
            return Ok(());
        }
        for child in children {
            visit(nif, schema, child, parents, root_id, visited, rows)?;
        }
        Ok(())
    }

    fn claim(
        nif: &NifFile,
        schema: &nif_core_native::schema::NifSchema,
        id: usize,
        visited: &mut FxHashSet<usize>,
    ) -> bool {
        if !visited.insert(id) {
            return false;
        }
        for child in nif.blocks[id].get_refs(schema) {
            if child >= 0 && (child as usize) < nif.blocks.len() {
                claim(nif, schema, child as usize, visited);
            }
        }
        true
    }

    for root in roots {
        visit(nif, schema, root, &parents, root, &mut visited, &mut rows)?;
    }
    Ok(rows)
}

/// Each block's scene-graph parent from the nodes' `Children` lists. The
/// Ref/Ptr walk can reach a node through an animation controller's targets
/// first, and a controller has no transform to contribute.
fn scene_parents(nif: &NifFile) -> FxHashMap<usize, usize> {
    let mut parents = FxHashMap::default();
    for (id, block) in nif.blocks.iter().enumerate() {
        let Some(NifValue::Array(children)) = block.get_field("Children") else {
            continue;
        };
        for child in children {
            if let NifValue::Ref(r) = child
                && *r >= 0
                && (*r as usize) < nif.blocks.len()
            {
                parents.insert(*r as usize, id);
            }
        }
    }
    parents
}

fn scene_ancestors(parents: &FxHashMap<usize, usize>, id: usize, root_id: usize) -> Vec<usize> {
    let mut chain = Vec::new();
    let mut current = id;
    while let Some(&parent) = parents.get(&current) {
        if parent == root_id || chain.len() > parents.len() {
            break;
        }
        chain.push(parent);
        current = parent;
    }
    chain
}

pub(crate) fn field<'a>(block: &'a NifBlock, name: &str) -> Result<&'a NifValue> {
    block.get_field(name).ok_or_else(|| {
        PrevisError::invalid(format!("{} block {} has no {name}", block.type_name, block.block_id))
    })
}

pub(crate) fn float(value: &NifValue) -> Option<f32> {
    match value {
        NifValue::Float(v) => Some(*v as f32),
        NifValue::Int(v) => Some(*v as f32),
        NifValue::UInt(v) => Some(*v as f32),
        _ => None,
    }
}

pub(crate) fn integer(block: &NifBlock, name: &str) -> Result<u64> {
    match field(block, name)? {
        NifValue::Int(v) if *v >= 0 => Ok(*v as u64),
        NifValue::UInt(v) => Ok(*v),
        other => Err(PrevisError::invalid(format!(
            "{} block {} field {name} is not an unsigned integer: {other:?}",
            block.type_name, block.block_id
        ))),
    }
}

pub(crate) fn vec3(value: &NifValue) -> Option<Vec3> {
    match value {
        NifValue::Vec3(v) => Some(*v),
        NifValue::Struct(fields) => Some([
            float(fields.get("x")?)?,
            float(fields.get("y")?)?,
            float(fields.get("z")?)?,
        ]),
        _ => None,
    }
}

/// Rows are `(m11, m21, m31)`, `(m12, m22, m32)`, `(m13, m23, m33)`.
pub(crate) fn matrix(value: &NifValue) -> Option<Mat3> {
    match value {
        NifValue::Matrix33(m) => Some(*m),
        NifValue::Struct(fields) => {
            let get = |name: &str| fields.get(name).and_then(float);
            Some([
                [get("m11")?, get("m21")?, get("m31")?],
                [get("m12")?, get("m22")?, get("m32")?],
                [get("m13")?, get("m23")?, get("m33")?],
            ])
        }
        _ => None,
    }
}

pub(crate) fn block_transform(block: &NifBlock) -> Result<Transform> {
    let rotation = matrix(field(block, "Rotation")?)
        .ok_or_else(|| PrevisError::invalid(format!("block {} Rotation", block.block_id)))?;
    let translation = vec3(field(block, "Translation")?)
        .ok_or_else(|| PrevisError::invalid(format!("block {} Translation", block.block_id)))?;
    let scale = float(field(block, "Scale")?)
        .ok_or_else(|| PrevisError::invalid(format!("block {} Scale", block.block_id)))?;
    Ok(Transform {
        rotation,
        translation,
        scale,
    })
}

pub(crate) fn bounding_sphere(block: &NifBlock) -> Result<(Vec3, f32)> {
    let NifValue::Struct(sphere) = field(block, "Bounding Sphere")? else {
        return Err(PrevisError::invalid(format!(
            "direct shape {} has no structured bounding sphere",
            block.block_id
        )));
    };
    let center = sphere.get("Center").and_then(vec3);
    let radius = sphere.get("Radius").and_then(float);
    match (center, radius) {
        (Some(center), Some(radius)) => Ok((center, radius)),
        _ => Err(PrevisError::invalid(format!(
            "direct shape {} bounding sphere is incomplete",
            block.block_id
        ))),
    }
}

fn has_flag(value: Option<&NifValue>, name: &str, bit: u64) -> bool {
    match value {
        Some(NifValue::Array(items)) => items
            .iter()
            .any(|item| matches!(item, NifValue::String(s) if s == name)),
        Some(NifValue::UInt(v)) => v & bit != 0,
        Some(NifValue::Int(v)) => (*v as u64) & bit != 0,
        _ => false,
    }
}

fn string_field(block: &NifBlock, name: &str) -> String {
    match block.get_field(name) {
        Some(NifValue::String(s)) => s.trim_end_matches('\0').to_string(),
        _ => String::new(),
    }
}

/// `(non_occluder, zbuffer_write)` as resolved from the shader's material.
pub(crate) fn shader_state(shader: Option<&NifBlock>, assets: &AssetResolver) -> Result<(bool, bool)> {
    let Some(shader) = shader else {
        return Ok((false, false));
    };
    let material = string_field(shader, "Name");
    let relative = material_relative_path(&material);
    let bytes = if material.is_empty() { None } else { assets.read(&relative)? };
    // Shipped previs lists shapes whose material file is missing (vanilla BrickWhite01R.BGSM is in no archive).
    // Failing here would drop their whole CELL's precombined geometry; the NIF's own flags decide instead.
    let Some(bytes) = bytes else {
        if relative.to_ascii_lowercase().ends_with(".mat") {
            return Ok((true, false));
        }
        let flags = shader.get_field("Shader Flags 2");
        let zbuffer_write = has_flag(flags, "ZBuffer_Write", ZBUFFER_WRITE_BIT);
        // FO3/FNV glows and light beams are effect shaders with no BGEM to carry a
        // non-occluder bit; those see-through volumes must not seal off what is behind them.
        return Ok((shader.type_name == EFFECT_SHADER && !zbuffer_write, zbuffer_write));
    };
    let lower = relative.to_ascii_lowercase();
    let header = if lower.ends_with(".bgsm") {
        materials_native::bgsm::parse(&bytes)
            .map_err(|e| PrevisError::invalid(format!("{relative}: {e}")))?
            .header
    } else if lower.ends_with(".bgem") {
        materials_native::bgem::parse(&bytes)
            .map_err(|e| PrevisError::invalid(format!("{relative}: {e}")))?
            .header
    } else if lower.ends_with(".mat") {
        let non_occluder = starfield_mat_non_occluder(&relative, bytes, assets)?;
        return Ok((non_occluder, !non_occluder));
    } else {
        return Err(PrevisError::unsupported(format!("unsupported direct-shape material: {relative}")));
    };
    // As CK, only NonOccluder decides: FO4's own alpha-tested walls and roofs occlude in shipped previs. Conversions
    // set the flag on their see-through materials (materials::convert, skyrim, gamebryo_nifs).
    Ok((header.non_occluder, header.zbuffer_write))
}

const ALPHA_SETTINGS: &str = "AlphaSettings";
const SEE_THROUGH_MAT_COMPONENTS: [&str; 5] =
    ["DecalSettings", "Translucency", "Refraction", "EffectSettings", "WaterSettings"];
const SEE_THROUGH_SHADER_MODELS: [&str; 10] =
    ["decal", "effect", "translucen", "refract", "glass", "hair", "water", "invisible", "transparen", "vegetation"];

/// Whether a Starfield JSON `.mat` (kept by `starfield:fo4 --native-assets`)
/// must not occlude. Walks the `Parent` chain to its shader model: only an
/// opaque `*standard*` model with no see-through component anywhere occludes.
/// Alpha settings count only with their opacity switched on: solid materials carry them with the switch left out.
/// Anything unresolved stays a non-occluding target, which only draws more.
fn starfield_mat_non_occluder(relative: &str, mut bytes: Vec<u8>, assets: &AssetResolver) -> Result<bool> {
    let mut current = relative.to_string();
    for _ in 0..16 {
        let mat: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| PrevisError::invalid(format!("{current}: {e}")))?;
        let root = &mat["Objects"][0];
        let components = root["Components"].as_array().map(Vec::as_slice).unwrap_or_default();
        for component in components {
            let kind = component["Type"].as_str().unwrap_or_default();
            let edge_falloff_on = kind.ends_with("LayeredEdgeFalloffComponent")
                && component["Data"]["ActiveLayersMask"].as_str().is_some_and(|mask| mask != "0");
            let opacity_on = kind.contains(ALPHA_SETTINGS) && is_true(&component["Data"]["HasOpacity"]);
            if edge_falloff_on || opacity_on || SEE_THROUGH_MAT_COMPONENTS.iter().any(|part| kind.contains(part)) {
                return Ok(true);
            }
        }
        let parent = root["Parent"].as_str().unwrap_or_default().to_ascii_lowercase().replace('\\', "/");
        let see_through = |model: &str| {
            !(model.contains("standard") || model.trim_end_matches(".mat") == "basematerial")
                || SEE_THROUGH_SHADER_MODELS.iter().any(|part| model.contains(part))
        };
        if parent.contains("/shadermodels/") {
            return Ok(see_through(parent.rsplit('/').next().unwrap_or_default()));
        }
        if parent.is_empty() {
            let model = components
                .iter()
                .find(|c| c["Type"].as_str().is_some_and(|kind| kind.ends_with("ShaderModelComponent")))
                .and_then(|c| c["Data"]["FileName"].as_str());
            return Ok(model.is_none_or(|model| see_through(&model.to_ascii_lowercase())));
        }
        current = material_relative_path(&parent);
        let Some(next) = assets.read(&current)? else {
            return Ok(true);
        };
        bytes = next;
    }
    Ok(true)
}

fn is_true(value: &serde_json::Value) -> bool {
    value.as_bool().unwrap_or_else(|| value.as_str().is_some_and(|text| text.eq_ignore_ascii_case("true")))
}

/// Strips absolute CK build prefixes through the embedded `materials/` segment.
pub fn material_relative_path(shader_name: &str) -> String {
    let normalized = shader_name.replace('\\', "/");
    let marker = "materials/";
    let tail = match normalized.to_ascii_lowercase().find(marker) {
        Some(offset) => normalized[offset + marker.len()..].to_string(),
        None => normalized,
    };
    format!("materials/{tail}")
}

/// A packed tri shape's vertex data followed by its triangles, from a NIF read
/// with `NifFile::from_bytes_raw_arrays`.
pub(crate) fn geometry_buffer(block: &NifBlock) -> Result<(u64, usize, usize, Vec<u8>)> {
    let descriptor = integer(block, "Vertex Desc")?;
    let triangle_count = integer(block, "Num Triangles")? as usize;
    let vertex_count = integer(block, "Num Vertices")? as usize;
    let data_size = integer(block, "Data Size")? as usize;
    let (Some(NifValue::Bytes(vertices)), Some(NifValue::Bytes(triangles))) =
        (block.get_field("Vertex Data"), block.get_field("Triangles"))
    else {
        return Err(PrevisError::invalid(format!(
            "packed tri shape {} has an invalid data size",
            block.block_id
        )));
    };
    if data_size == 0 || vertices.len() + triangles.len() != data_size {
        return Err(PrevisError::invalid(format!(
            "packed tri shape {} has an invalid data size",
            block.block_id
        )));
    }
    let stride = ((descriptor & 0xF) * 4) as usize;
    if vertex_count * stride + triangle_count * 6 != data_size {
        return Err(PrevisError::invalid(format!(
            "packed tri shape {} geometry size is inconsistent",
            block.block_id
        )));
    }
    Ok((descriptor, vertex_count, triangle_count, [vertices.as_slice(), triangles].concat()))
}

pub(crate) fn decode_positions(descriptor: u64, vertex_count: usize, data: &[u8]) -> Result<Vec<Vec3>> {
    let stride = ((descriptor & 0xF) * 4) as usize;
    if stride == 0 {
        return Err(PrevisError::invalid("vertex descriptor has a zero stride"));
    }
    let precision = descriptor & POSITION_PRECISION_MASK;
    let full = precision == 0 || precision == POSITION_PRECISION_MASK;
    let position_size = if full { 12 } else { 6 };
    if position_size > stride {
        return Err(PrevisError::invalid("vertex stride is smaller than its position"));
    }
    Ok((0..vertex_count)
        .map(|index| {
            let base = index * stride;
            if full {
                [0, 4, 8].map(|o| f32::from_le_bytes(data[base + o..base + o + 4].try_into().unwrap()))
            } else {
                [0, 2, 4].map(|o| {
                    half::f16::from_bits(u16::from_le_bytes([data[base + o], data[base + o + 1]])).to_f32()
                })
            }
        })
        .collect())
}

pub(crate) fn decode_indices(descriptor: u64, vertex_count: usize, triangle_count: usize, data: &[u8]) -> Vec<u16> {
    let offset = vertex_count * ((descriptor & 0xF) * 4) as usize;
    (0..triangle_count * 3)
        .map(|i| u16::from_le_bytes([data[offset + i * 2], data[offset + i * 2 + 1]]))
        .collect()
}

/// World-space bounding spheres of a model's shapes placed by `placement`,
/// merged the way CK derives a reference's runtime bound.
pub fn model_bound(nif: &NifFile, placement: &Transform) -> Result<(Vec3, f32)> {
    placed_bound(&bound_rows(nif)?, placement)
}

pub(crate) fn shape_transforms(nif: &NifFile) -> Result<FxHashMap<usize, Transform>> {
    let mut transforms = FxHashMap::default();
    for row in shape_rows(nif)? {
        // A reference replaces the model root's transform when loading its 3D.
        let mut transform = if row.is_root {
            Transform::IDENTITY
        } else {
            block_transform(&nif.blocks[row.shape_id])?
        };
        for parent in row.parent_ids {
            transform = block_transform(&nif.blocks[parent])?.compose(&transform);
        }
        transforms.insert(row.shape_id, transform);
    }
    Ok(transforms)
}

/// A shape's local bounding sphere and its transform chain up to the model
/// root, which is all `placed_bound` needs from the NIF.
pub struct BoundRow {
    center: Vec3,
    radius: f32,
    chain: Vec<Transform>,
}

pub fn bound_rows(nif: &NifFile) -> Result<Vec<BoundRow>> {
    let mut rows = Vec::new();
    for row in shape_rows(nif)? {
        let block = &nif.blocks[row.shape_id];
        let mut chain = Vec::with_capacity(row.parent_ids.len() + 1);
        if !row.is_root {
            chain.push(block_transform(block)?);
        }
        for &parent in &row.parent_ids {
            chain.push(block_transform(&nif.blocks[parent])?);
        }
        let (center, radius) = bounding_sphere(block)?;
        rows.push(BoundRow { center, radius, chain });
    }
    Ok(rows)
}

impl BoundRow {
    pub fn under(&self, placement: &Transform) -> BoundRow {
        let mut chain = self.chain.clone();
        chain.push(*placement);
        BoundRow { center: self.center, radius: self.radius, chain }
    }
}

pub fn placed_bound(rows: &[BoundRow], placement: &Transform) -> Result<(Vec3, f32)> {
    let mut bounds = Vec::with_capacity(rows.len());
    for row in rows {
        let mut transforms = row.chain.clone();
        transforms.push(*placement);
        let mut radius = row.radius;
        for transform in &transforms {
            radius = transform.scale.abs() * radius;
        }
        bounds.push((crate::f32ops::apply_chain(&row.center, &transforms), radius));
    }
    crate::scene::merged_bound(&bounds)
}

pub fn direct_shapes(bytes: &[u8], assets: &AssetResolver) -> Result<Vec<DirectShape>> {
    let nif = NifFile::from_bytes_raw_arrays(bytes, None)
        .map_err(|e| PrevisError::invalid(format!("NIF parse failed: {e}")))?;
    let mut shapes = Vec::new();
    for row in shape_rows(&nif)? {
        // The game never draws editor-marker subtrees; their closed hulls would
        // seal a pocket around the spot they mark (a spawn point in a room).
        let in_marker = std::iter::once(row.shape_id).chain(row.parent_ids.iter().copied()).any(|id| {
            let name = crate::group::block_name(&nif.blocks[id]);
            crate::group::MARKER_NAME_PARTS.iter().any(|part| name.contains(part))
        });
        if in_marker {
            continue;
        }
        let block = &nif.blocks[row.shape_id];
        let mut transforms = Vec::with_capacity(row.parent_ids.len() + 1);
        if !row.is_root {
            transforms.push(block_transform(block)?);
        }
        for &parent in &row.parent_ids {
            transforms.push(block_transform(&nif.blocks[parent])?);
        }
        let (bound_center, bound_radius) = bounding_sphere(block)?;
        let shader = row.shader_id.map(|id| &nif.blocks[id]);
        let (non_occluder, zbuffer_write) = shader_state(shader, assets)?;
        let is_lighting = shader.is_some_and(|s| s.type_name == LIGHTING_SHADER);
        let occludes = !non_occluder && (!is_lighting || zbuffer_write);
        let (descriptor, vertex_count, triangle_count, data) = geometry_buffer(block)?;
        let positions = decode_positions(descriptor, vertex_count, &data)?;
        let root_billboard = nif.blocks.get(root_of(&nif)).is_some_and(|b| b.type_name == BILLBOARD);
        // The outermost billboard: `transforms` index of its transform, or past the end for a billboard root.
        let billboard = row.parent_ids.iter().rposition(|&p| nif.blocks[p].type_name == BILLBOARD).map(|k| k + usize::from(!row.is_root));
        if let Some(at) = billboard.or(root_billboard.then_some(transforms.len())) {
            // shortcut: a billboard nested in another is bounded in its static pose below the outer one; bound each
            // level if one turns up.
            let reach = positions.iter().map(|p| length(&crate::f32ops::apply_chain(p, &transforms[..at]))).fold(0.0f32, f32::max);
            shapes.push(DirectShape {
                positions: billboard_cube(reach),
                indices: CUBE_TRIANGLES.to_vec(),
                transforms: transforms[at..].to_vec(),
                bound_center: [0.0; 3],
                bound_radius: reach,
                occludes: false,
                billboard: true,
            });
            continue;
        }
        shapes.push(DirectShape {
            positions,
            indices: decode_indices(descriptor, vertex_count, triangle_count, &data),
            transforms,
            bound_center,
            bound_radius,
            occludes,
            billboard: false,
        });
    }
    Ok(shapes)
}

const BILLBOARD: &str = "NiBillboardNode";

/// The corners' triangles of [`billboard_cube`], corner `i` at `(±, ±, ±)` by bits 0, 1, 2 of `i`.
const CUBE_TRIANGLES: [u16; 36] =
    [0, 2, 6, 0, 6, 4, 1, 5, 7, 1, 7, 3, 0, 4, 5, 0, 5, 1, 2, 3, 7, 2, 7, 6, 0, 1, 3, 0, 3, 2, 4, 6, 7, 4, 7, 5];

/// A billboard turns its subtree to face the camera about its own origin, so its vertices are drawn anywhere within
/// `reach` of it: the cube around that sphere stands in for them, whatever the billboard's turn.
fn billboard_cube(reach: f32) -> Vec<Vec3> {
    (0..8).map(|i| std::array::from_fn(|a| if i >> a & 1 == 1 { reach } else { -reach })).collect()
}

fn length(v: &Vec3) -> f32 {
    ((v[0] as f64).powi(2) + (v[1] as f64).powi(2) + (v[2] as f64).powi(2)).sqrt() as f32
}

fn root_of(nif: &NifFile) -> usize {
    nif.header.footer_roots.first().copied().unwrap_or(0).max(0) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_materialless_effect_shader_occludes_only_when_it_writes_depth() {
        let shader = |type_name: &str, flags2: u64| {
            let mut block = NifBlock::new(0, type_name.to_string());
            block.fields = [
                ("Name".to_string(), NifValue::String(String::new())),
                ("Shader Flags 2".to_string(), NifValue::UInt(flags2)),
            ]
            .into_iter()
            .collect();
            block
        };
        let assets = AssetResolver::new(Vec::new(), &[]).unwrap();
        let state = |block: NifBlock| shader_state(Some(&block), &assets).unwrap();
        assert_eq!(state(shader(EFFECT_SHADER, 0)), (true, false));
        assert_eq!(state(shader(EFFECT_SHADER, ZBUFFER_WRITE_BIT)), (false, true));
        assert_eq!(state(shader(LIGHTING_SHADER, 0)), (false, false));

        let missing = |material: &str| {
            let mut block = shader(LIGHTING_SHADER, ZBUFFER_WRITE_BIT);
            block.fields.insert("Name".to_string(), NifValue::String(material.to_string()));
            state(block)
        };
        assert_eq!(missing("Materials\\gone.bgsm"), (false, true), "a missing material leaves the NIF's flags");
        assert_eq!(missing("Materials\\gone.mat"), (true, false), "an unresolved Starfield material never occludes");
    }

    #[test]
    fn only_the_non_occluder_bit_stops_a_bgsm_occluding() {
        let state = |alpha_test: bool, blend: u8, non_occluder: bool| {
            let mut data = materials_native::bgsm::BgsmData::default();
            data.header.signature = u32::from_le_bytes(*b"BGSM");
            data.header.version = 2;
            data.header.zbuffer_write = true;
            data.header.alpha_test = alpha_test;
            data.header.alpha_blend_mode0 = blend;
            data.header.non_occluder = non_occluder;
            let root = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(root.path().join("materials")).unwrap();
            std::fs::write(root.path().join("materials/w.bgsm"), materials_native::bgsm::write(&data)).unwrap();
            let assets = AssetResolver::new(vec![root.path().to_path_buf()], &[]).unwrap();
            let mut block = NifBlock::new(0, LIGHTING_SHADER.to_string());
            block.fields = [("Name".to_string(), NifValue::String("Materials\\w.bgsm".to_string()))].into_iter().collect();
            shader_state(Some(&block), &assets).unwrap()
        };
        assert_eq!(state(false, 0, false), (false, true));
        assert_eq!(state(true, 0, false), (false, true), "an alpha-tested FO4 wall occludes, as in CK");
        assert_eq!(state(false, 1, false), (false, true));
        assert_eq!(state(true, 0, true), (true, true));
    }

    fn mat(parent: &str, component: &str) -> String {
        format!(r#"{{"Objects":[{{"Components":[{{"Data":{{}},"Type":"{component}"}}],"Parent":"{parent}"}}]}}"#)
    }

    fn mat_state(name: &str, files: &[(&str, String)]) -> (bool, bool) {
        let root = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let assets = AssetResolver::new(vec![root.path().to_path_buf()], &[]).unwrap();
        let mut block = NifBlock::new(0, LIGHTING_SHADER.to_string());
        block.fields = [("Name".to_string(), NifValue::String(name.to_string()))].into_iter().collect();
        shader_state(Some(&block), &assets).unwrap()
    }

    #[test]
    fn a_starfield_mat_occludes_only_through_an_opaque_standard_shader_model() {
        let models = "materials/Starfield/layered/shadermodels";
        let painted = [
            ("materials/starfield/a/paint.mat", mat("materials/Starfield/b/base.mat", "BSComponentDB::CTName")),
            ("materials/starfield/b/base.mat", mat(&format!("{models}/1LayerStandard.mat"), "BSMaterial::LayerID")),
        ];
        assert_eq!(mat_state("Materials\\Starfield\\a\\paint.mat", &painted), (false, true));

        let decal = [("materials/starfield/a/decal.mat", mat(&format!("{models}/1layerstandarddecalemissive.mat"), "BSComponentDB::CTName"))];
        assert_eq!(mat_state("Materials\\Starfield\\a\\decal.mat", &decal), (true, false));

        let alpha = |data: &str| {
            let text = mat(&format!("{models}/1layerstandard.mat"), "BSMaterial::AlphaSettingsComponent").replace(r#""Data":{}"#, &format!(r#""Data":{data}"#));
            mat_state("Materials\\Starfield\\a\\grate.mat", &[("materials/starfield/a/grate.mat", text)])
        };
        for (data, state) in [(r#"{"HasOpacity":true}"#, (true, false)), (r#"{"HasOpacity":"true"}"#, (true, false)), (r#"{"HasOpacity":false}"#, (false, true)), ("{}", (false, true))] {
            assert_eq!(alpha(data), state, "{data}");
        }

        for (model, state) in [("BaseMaterial", (false, true)), ("2LayerStandard", (false, true)), ("1LayerEffectGlass", (true, false)), ("1LayerStandardDecal", (true, false))] {
            let text = mat("", "BSMaterial::ShaderModelComponent").replace(r#""Data":{}"#, &format!(r#""Data":{{"FileName":"{model}"}}"#));
            assert_eq!(mat_state("Materials\\Starfield\\a\\root.mat", &[("materials/starfield/a/root.mat", text)]), state, "{model}");
        }

        let orphan = [("materials/starfield/a/orphan.mat", mat("materials/Starfield/missing.mat", "BSComponentDB::CTName"))];
        assert_eq!(mat_state("Materials\\Starfield\\a\\orphan.mat", &orphan), (true, false));
    }
}
