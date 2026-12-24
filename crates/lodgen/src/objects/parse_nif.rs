use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use anyhow::anyhow;
use materials_native::base::BaseHeader;
use materials_native::bgem::BgemData;
use materials_native::bgsm::BgsmData;
use nif_core_native::model::{NifBlock, NifFile, NifValue};
use nif_core_native::operations::access::{array, index_sensitive_geometry_reason, rotation_rows};

use crate::asset_source::{self, ResolvedAsset};
use crate::descriptors::BBox;
use crate::input::StaticDesc;
use crate::objects::geometry::LodGeometry;
use crate::objects::static_desc::{ShaderKind, ShapeDesc, ShapeFlags};
use crate::progress::QuadCtx;

type Mat4 = [[f32; 4]; 4];
type Mat3 = [[f32; 3]; 3];

const NODE_TYPES: [&str; 7] =
    ["NiNode", "BSFadeNode", "BSOrderedNode", "BSMultiBoundNode", "BSLeafAnimNode", "NiSwitchNode", "NiBillboardNode"];

const FLAGS1_NAMES: [(&str, u32); 20] = [
    ("specular", 0),
    ("skinned", 1),
    ("vertexalpha", 3),
    ("greyscaletopalettecolor", 4),
    ("greyscaletopalettealpha", 5),
    ("usefalloff", 6),
    ("environmentmapping", 7),
    ("rgbfalloff", 8),
    ("castshadows", 9),
    ("face", 10),
    ("modelspacenormals", 12),
    ("refraction", 15),
    ("hair", 18),
    ("skintint", 21),
    ("ownemit", 22),
    ("decal", 26),
    ("dynamicdecal", 27),
    ("externalemittance", 29),
    ("softeffect", 30),
    ("zbuffertest", 31),
];

const FLAGS2_NAMES: [(&str, u32); 7] = [
    ("zbufferwrite", 0),
    ("lodobjects", 2),
    ("nofade", 3),
    ("doublesided", 4),
    ("vertexcolors", 5),
    ("glowmap", 6),
    ("transformchanged", 7),
];

static NIF_CACHE: LazyLock<Mutex<HashMap<ResolvedAsset, Arc<NifFile>>>> = LazyLock::new(Default::default);

fn nif_cache() -> MutexGuard<'static, HashMap<ResolvedAsset, Arc<NifFile>>> {
    NIF_CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn parse_nif(stat: &StaticDesc, level: usize, ctx: &QuadCtx) -> anyhow::Result<Vec<ShapeDesc>> {
    load_shapes(stat, level, ctx, true)
}

pub fn parse_nif_unretained(stat: &StaticDesc, level: usize, ctx: &QuadCtx) -> anyhow::Result<Vec<ShapeDesc>> {
    load_shapes(stat, level, ctx, false)
}

pub fn clear_nif_cache() {
    nif_cache().clear();
}

fn load_shapes(stat: &StaticDesc, level: usize, ctx: &QuadCtx, cached: bool) -> anyhow::Result<Vec<ShapeDesc>> {
    let Some(model) = stat.lod_models.get(level).and_then(Option::as_deref) else {
        return Ok(Vec::new());
    };
    if !model.to_lowercase().contains(".nif") {
        return Ok(Vec::new());
    }
    let dirs = &ctx.paths.data_dirs;
    let asset = resolve_model(dirs, model).ok_or_else(|| anyhow!("LOD model not found in data_dirs: {model}"))?;
    let nif = if cached {
        let hit = nif_cache().get(&asset).cloned();
        match hit {
            Some(nif) => nif,
            None => {
                let nif = Arc::new(decode_nif(dirs, &asset, model)?);
                Arc::clone(nif_cache().entry(asset).or_insert(nif))
            }
        }
    } else {
        Arc::new(decode_nif(dirs, &asset, model)?)
    };
    if !nif.get_block(0).is_some_and(|root| NODE_TYPES.contains(&root.type_name.as_str())) {
        anyhow::bail!("{model}: unexpected root node (not a NiNode)");
    }
    Ok(iterate_nif(&nif, stat, level, ctx))
}

fn resolve_model(dirs: &[PathBuf], model: &str) -> Option<ResolvedAsset> {
    asset_source::resolve(dirs, model).or_else(|| {
        let lower = model.to_lowercase();
        if lower.contains("meshes\\") || lower.contains("meshes/") {
            return None;
        }
        asset_source::resolve(dirs, &format!("Meshes\\{model}"))
    })
}

fn decode_nif(dirs: &[PathBuf], asset: &ResolvedAsset, model: &str) -> anyhow::Result<NifFile> {
    let bytes = asset_source::read(dirs, asset).map_err(|error| anyhow!("read {model}: {error}"))?;
    NifFile::from_bytes_lean(&bytes, None).map_err(|error| anyhow!("read {model}: {error}"))
}

pub(crate) fn refresh_shapes_for_stat(shapes: &mut [ShapeDesc], stat: &StaticDesc) {
    for shape in shapes {
        shape.translation = stat.pos;
        shape.rotation = rotation_from_ref(stat.rot);
        shape.enable_parent = stat.enable_parent;
        shape.ref_flags = stat.ref_flags;
    }
}

pub(crate) fn rotation_from_ref(rot: [f32; 3]) -> [[f32; 3]; 3] {
    let (sx, cx) = (-rot[0]).sin_cos();
    let (sy, cy) = (-rot[1]).sin_cos();
    let (sz, cz) = (-rot[2]).sin_cos();
    let rx = [[1.0, 0.0, 0.0], [0.0, cx, -sx], [0.0, sx, cx]];
    let ry = [[cy, 0.0, sy], [0.0, 1.0, 0.0], [-sy, 0.0, cy]];
    let rz = [[cz, -sz, 0.0], [sz, cz, 0.0], [0.0, 0.0, 1.0]];
    mul3(&mul3(&rx, &ry), &rz)
}

pub fn iterate_nif(nif: &NifFile, stat: &StaticDesc, level: usize, ctx: &QuadCtx) -> Vec<ShapeDesc> {
    let model = stat.lod_models.get(level).and_then(Option::as_deref).unwrap_or("");
    let mut walk = Walk {
        nif,
        stat,
        data_dirs: &ctx.paths.data_dirs,
        model,
        fade_node_transform: model.to_lowercase().contains("lod"),
        shapes: Vec::new(),
    };
    if nif.get_block(0).is_some() {
        walk.node(0, &identity4(), 1.0);
    }
    walk.shapes
}

/// The specular scale pair of a BGSM: (strength, smoothness).
pub(crate) fn bgsm_specular_pair(bgsm: &BgsmData) -> (f32, f32) {
    let strength = if bgsm.SpecularEnabled { bgsm.SpecularMult * bgsm.SpecularMult } else { 0.0 };
    (strength, bgsm.Smoothness * bgsm.Smoothness)
}

pub(crate) fn identity4() -> [[f32; 4]; 4] {
    crate::input::identity_part_transform()
}

struct Walk<'a> {
    nif: &'a NifFile,
    stat: &'a StaticDesc,
    data_dirs: &'a [PathBuf],
    model: &'a str,
    fade_node_transform: bool,
    shapes: Vec<ShapeDesc>,
}

impl<'a> Walk<'a> {
    fn block_at(&self, value: Option<&NifValue>) -> Option<&'a NifBlock> {
        usize::try_from(read_ref(value)).ok().and_then(|index| self.nif.get_block(index))
    }

    fn node(&mut self, index: usize, parent: &Mat4, parent_scale: f32) {
        let block = &self.nif.blocks[index];
        if read_unsigned(block.get_field("Flags")).is_some_and(|flags| flags & 1 != 0) {
            return;
        }
        if clean_name(&read_string(block.get_field("Name"))).to_lowercase().contains("editormarker") {
            return;
        }
        let transform =
            if block.type_name == "BSFadeNode" && !self.fade_node_transform { *parent } else { mul4(parent, &local_matrix(block)) };
        let scale = read_number(block.get_field("Scale")).unwrap_or(1.0) * parent_scale;
        for child in array(block.get_field("Children")) {
            let Ok(child_index) = usize::try_from(read_ref(Some(child))) else { continue };
            let Some(child_block) = self.nif.get_block(child_index) else { continue };
            let type_name = child_block.type_name.as_str();
            if NODE_TYPES.contains(&type_name) {
                self.node(child_index, &transform, scale);
            } else if is_geometry_type(type_name) {
                self.geometry(child_block, &transform, scale);
            }
        }
    }

    fn geometry(&mut self, block: &NifBlock, node_transform: &Mat4, node_scale: f32) {
        if let Some(reason) = index_sensitive_geometry_reason(self.nif, block) {
            eprintln!("[lodgen] {}: skipped shape {}: {reason}", self.model, block.block_id);
            return;
        }
        let skin = block.get_field("Skin").or_else(|| block.get_field("Skin Instance"));
        if read_ref(skin) != -1 {
            return;
        }
        let name = clean_name(&read_string(block.get_field("Name")));
        if name.to_lowercase().contains("editormarker") {
            return;
        }
        let Some(mut shape) = self.describe(block, name) else { return };
        if shape.geometry.triangles.is_empty() {
            return;
        }
        let mut local = local_matrix(block);
        for row in &mut local[..3] {
            row[3] *= node_scale;
        }
        shape.node_transform = mul4(node_transform, &local);
        shape.node_scale = read_number(block.get_field("Scale")).unwrap_or(1.0) * node_scale;
        self.shapes.push(shape);
    }

    fn describe(&self, block: &NifBlock, name: String) -> Option<ShapeDesc> {
        let stat = self.stat;
        let mut flags = ShapeFlags::empty();
        if name.to_lowercase().contains("passthru") || stat.material_name.to_lowercase().contains("passthru") {
            flags |= ShapeFlags::IS_PASSTHRU;
        }
        if stat.base_flags & 0x1 != 0 {
            flags |= ShapeFlags::IS_GROUP;
        }
        if stat.is_billboard {
            flags |= ShapeFlags::IS_BILLBOARD;
        }
        flags |= if stat.is_grass { ShapeFlags::IS_GRASS } else { ShapeFlags::HAS_LOD_FLAG };
        let geometry = self.extract_geometry(block)?;
        if geometry.uvcoords.is_empty() {
            return None;
        }
        let raw_vertex_count = geometry.vertices.len();
        let mut shape = ShapeDesc {
            name,
            static_model: self.model.to_lowercase(),
            geometry,
            flags,
            textures: std::array::from_fn(|slot| {
                match slot {
                    0 => "Textures\\Shared\\FlatWhite01_d.dds",
                    1 => "Textures\\Shared\\FlatFlat_n.dds",
                    7 => "Textures\\Shared\\White01_s.dds",
                    _ => "",
                }
                .to_string()
            }),
            source_materials: Vec::new(),
            textures_key: String::new(),
            texture_clamp_mode: 0,
            alpha_threshold: 128,
            alpha_flags: 4844,
            backlight_power: 0.0,
            specular_strength: 1.0,
            smoothness: 1.0,
            grayscale_to_palette_scale: 1.0,
            enable_parent: stat.enable_parent,
            shader_type: ShaderKind::None,
            x: 0.0,
            y: 0.0,
            bounding_box: BBox::empty(),
            segments: Vec::new(),
            uv_scale: [1.0, 1.0],
            uv_offset: [0.0, 0.0],
            ref_flags: stat.ref_flags,
            node_transform: identity4(),
            node_scale: 1.0,
            translation: stat.pos,
            rotation: rotation_from_ref(stat.rot),
            bto_translation: None,
            bto_scale: None,
        };

        if let Some(alpha) = self.block_at(block.get_field("Alpha Property")).filter(|b| b.type_name == "NiAlphaProperty") {
            shape.flags |= ShapeFlags::IS_ALPHA;
            if let Some(threshold) = read_unsigned(alpha.get_field("Threshold")) {
                shape.alpha_threshold = threshold as u8;
            }
            if let Some(alpha_flags) = read_unsigned(alpha.get_field("Flags")) {
                shape.alpha_flags = alpha_flags as u16;
            }
        }
        if let Some(shader) = self.block_at(block.get_field("Shader Property")) {
            match shader.type_name.as_str() {
                "BSEffectShaderProperty" => {
                    shape.shader_type = ShaderKind::Effect;
                    self.effect_shader(&mut shape, shader);
                }
                "BSLightingShaderProperty" => {
                    shape.shader_type = ShaderKind::Lighting;
                    self.lighting_shader(&mut shape, shader);
                }
                _ => {}
            }
        }

        if stat.base_flags & 0x40 != 0 {
            let name = shape.name.to_lowercase();
            shape.flags |= ShapeFlags::IS_TREE
                | if name.contains("flattrunk") {
                    ShapeFlags::IS_FLAT_TRUNK
                } else if name.contains("trunk") {
                    ShapeFlags::IS_TRUNK
                } else if name.contains("crown") {
                    ShapeFlags::IS_CROWN
                } else if shape.flags.contains(ShapeFlags::IS_ALPHA) {
                    if raw_vertex_count < 32 { ShapeFlags::IS_FLAT_TRUNK } else { ShapeFlags::IS_CROWN }
                } else {
                    ShapeFlags::IS_TRUNK
                };
        }
        let mode = shape.texture_clamp_mode;
        let (clamp_u, clamp_v) = (mode == 0 || mode == 1, mode == 0 || mode == 2);
        for uv in &mut shape.geometry.uvcoords {
            if clamp_u {
                uv[0] = uv[0].clamp(0.0, 1.0);
            }
            if clamp_v {
                uv[1] = uv[1].clamp(0.0, 1.0);
            }
        }
        if !shape.flags.intersects(ShapeFlags::IS_BILLBOARD | ShapeFlags::IS_FLAT_TRUNK) {
            shape.geometry.remove_duplicate(true);
        }
        let mut seen = HashSet::new();
        shape.geometry.triangles.retain(|triangle| seen.insert(*triangle));
        if shape.geometry.vertex_colors.is_empty() {
            shape.flags.remove(ShapeFlags::HAS_VERTEX_COLOR | ShapeFlags::HAS_VERTEX_ALPHA);
        } else {
            shape.flags |= ShapeFlags::HAS_VERTEX_COLOR;
        }
        for texture in &mut shape.textures {
            *texture = if has_dds(texture) { strip_data_prefix(texture).to_string() } else { String::new() };
        }
        shape.name = clean_name(&shape.name);
        Some(shape)
    }

    fn extract_geometry(&self, block: &NifBlock) -> Option<LodGeometry> {
        let mut geometry = LodGeometry::new();
        if let Some(NifValue::Array(entries)) = block.get_field("Vertex Data")
            && !entries.is_empty()
        {
            let mut colors = Vec::new();
            let mut any_color = false;
            for entry in entries {
                let NifValue::Struct(vertex) = entry else { continue };
                geometry.vertices.push(read_vec3(vertex.get("Vertex")).unwrap_or([0.0; 3]));
                geometry.uvcoords.push(read_uv(vertex.get("UV")).unwrap_or([0.0; 2]));
                geometry.normals.push(read_vec3(vertex.get("Normal")).unwrap_or([0.0, 0.0, 1.0]));
                geometry.tangents.push(read_vec3(vertex.get("Tangent")).unwrap_or([1.0, 0.0, 0.0]));
                geometry
                    .bitangents
                    .push(["Bitangent X", "Bitangent Y", "Bitangent Z"].map(|key| read_number(vertex.get(key)).unwrap_or(0.0)));
                let color = vertex.get("Vertex Colors");
                any_color |= color.is_some();
                colors.push(read_color4(color).unwrap_or([1.0; 4]));
            }
            if any_color {
                geometry.vertex_colors = colors;
            }
            geometry.triangles = read_triangles(block.get_field("Triangles"));
            return Some(geometry);
        }

        let data = self.block_at(block.get_field("Data"))?;
        let vec3s = |name: &str, default: [f32; 3]| -> Vec<[f32; 3]> {
            array(data.get_field(name)).iter().map(|v| read_vec3(Some(v)).unwrap_or(default)).collect()
        };
        geometry.vertices = vec3s("Vertices", [0.0; 3]);
        geometry.normals = vec3s("Normals", [0.0, 0.0, 1.0]);
        geometry.tangents = vec3s("Tangents", [1.0, 0.0, 0.0]);
        geometry.bitangents = vec3s("Bitangents", [0.0; 3]);
        if let Some(NifValue::Array(set)) = array(data.get_field("UV Sets")).first() {
            geometry.uvcoords = set.iter().map(|uv| read_uv(Some(uv)).unwrap_or([0.0; 2])).collect();
        }
        geometry.vertex_colors =
            array(data.get_field("Vertex Colors")).iter().map(|c| read_color4(Some(c)).unwrap_or([1.0; 4])).collect();
        geometry.triangles = if data.type_name == "NiTriStripsData" || block.type_name == "NiTriStrips" {
            read_strips(data)
        } else {
            read_triangles(data.get_field("Triangles"))
        };
        Some(geometry)
    }

    fn effect_shader(&self, shape: &mut ShapeDesc, shader: &NifBlock) {
        shape.flags |= ShapeFlags::IS_PASSTHRU;
        let source = read_string(shader.get_field("Source Texture"));
        if !source.is_empty() {
            shape.textures[0] = source.to_lowercase();
        }
        let greyscale = read_string(shader.get_field("Greyscale Texture"));
        if !greyscale.is_empty() {
            shape.textures[3] = greyscale.to_lowercase();
        }
        let (flags1, flags2) = shader_flags(shader);
        shared_shader_flags(shape, flags1, flags2);
        let greyscale_dds = has_dds(&shape.textures[3]);
        if flags1 & 0x10 != 0 && greyscale_dds {
            shape.flags |= ShapeFlags::IS_GREYSCALE_TO_PALETTE;
        }
        if flags1 & 0x20 != 0 && greyscale_dds {
            shape.flags |= ShapeFlags::IS_GREYSCALE_TO_ALPHA;
        }
        shader_uv_state(shape, shader);
        let name = read_string(shader.get_field("Name")).to_lowercase();
        if name.contains(".bgem") {
            shape.source_materials.push(name.clone());
            let swapped = swap_material(&name, &self.stat.material_swap);
            if let Some(material) = read_material(self.data_dirs, &swapped).and_then(|b| materials_native::bgem::parse(&b).ok()) {
                apply_bgem(shape, &material);
            }
        }
    }

    fn lighting_shader(&self, shape: &mut ShapeDesc, shader: &NifBlock) {
        shader_uv_state(shape, shader);
        let (flags1, flags2) = shader_flags(shader);
        if flags1 & 0xC00_0000 != 0 && !shape.flags.contains(ShapeFlags::IS_PASSTHRU) {
            shape.flags |= ShapeFlags::IS_DECAL;
        }
        shared_shader_flags(shape, flags1, flags2);
        shape.backlight_power = read_number(shader.get_field("Backlight Power")).unwrap_or(0.0);
        shape.specular_strength = read_number(shader.get_field("Specular Strength")).unwrap_or(1.0);
        shape.smoothness = read_number(shader.get_field("Smoothness")).unwrap_or(1.0);
        shape.grayscale_to_palette_scale = read_number(shader.get_field("Grayscale to Palette Scale")).unwrap_or(1.0);
        if let Some(texture_set) = self.block_at(shader.get_field("Texture Set")) {
            for (slot, item) in array(texture_set.get_field("Textures")).iter().take(10).enumerate() {
                if let NifValue::String(texture) = item {
                    shape.textures[slot] = texture.trim_end_matches('\0').to_lowercase().replace('/', "\\");
                }
            }
        }
        let greyscale_dds = has_dds(&shape.textures[3]);
        if flags1 & 0x10 != 0 && greyscale_dds {
            shape.flags |= ShapeFlags::IS_GREYSCALE_TO_PALETTE;
        }
        if flags1 & 0x20 != 0 && greyscale_dds {
            shape.flags |= ShapeFlags::IS_GREYSCALE_TO_ALPHA;
        }
        let name = read_string(shader.get_field("Name")).to_lowercase();
        if name.contains(".bgsm") {
            shape.source_materials.push(name.clone());
            let swapped = swap_material(&name, &self.stat.material_swap);
            if let Some(material) = read_material(self.data_dirs, &swapped).and_then(|b| materials_native::bgsm::parse(&b).ok()) {
                apply_bgsm(shape, &material);
            }
        }
    }
}

fn shared_shader_flags(shape: &mut ShapeDesc, flags1: u64, flags2: u64) {
    if flags2 & 0x20 != 0 && !shape.geometry.vertex_colors.is_empty() {
        shape.flags |= ShapeFlags::HAS_VERTEX_COLOR;
    }
    if flags1 & 0x8 != 0 {
        shape.flags |= ShapeFlags::HAS_VERTEX_ALPHA;
    }
    if flags2 & 0x10 != 0 {
        shape.flags |= ShapeFlags::IS_DOUBLE_SIDED;
    }
}

fn is_geometry_type(type_name: &str) -> bool {
    matches!(type_name, "NiTriShape" | "NiTriStrips" | "BSSubIndexTriShape" | "BSMeshLODTriShape" | "BSDynamicTriShape")
        || type_name.contains("BSTriShape")
}

fn shader_flags(shader: &NifBlock) -> (u64, u64) {
    (flag_bits(shader.get_field("Shader Flags 1"), &FLAGS1_NAMES), flag_bits(shader.get_field("Shader Flags 2"), &FLAGS2_NAMES))
}

fn flag_bits(value: Option<&NifValue>, names: &[(&str, u32)]) -> u64 {
    let bit = |name: &str| {
        let key = alnum_lower(name);
        names.iter().find(|(known, _)| *known == key).map_or(0, |(_, bit)| 1u64 << bit)
    };
    match value {
        Some(NifValue::UInt(bits)) => *bits,
        Some(NifValue::Int(bits)) if *bits >= 0 => *bits as u64,
        Some(NifValue::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                NifValue::String(name) => Some(bit(name)),
                _ => None,
            })
            .fold(0, |bits, b| bits | b),
        Some(NifValue::String(name)) => bit(name),
        _ => 0,
    }
}

fn shader_uv_state(shape: &mut ShapeDesc, shader: &NifBlock) {
    shape.texture_clamp_mode = match shader.get_field("Texture Clamp Mode") {
        Some(NifValue::String(mode)) => match alnum_lower(mode).as_str() {
            "clampsclampt" => 0,
            "clampswrapt" => 1,
            "wrapsclampt" => 2,
            _ => 3,
        },
        other => read_unsigned(other).map_or(3, |mode| mode as u32),
    };
    if let Some(scale) = read_uv(shader.get_field("UV Scale")) {
        shape.uv_scale = scale;
    }
    if let Some(offset) = read_uv(shader.get_field("UV Offset")) {
        shape.uv_offset = offset;
    }
}

fn swap_material(name: &str, swaps: &BTreeMap<String, String>) -> String {
    let stripped = strip_data_prefix(name);
    if let Some(value) = swaps.get(stripped) {
        return value.clone();
    }
    let lower = stripped.to_lowercase();
    for (key, value) in swaps.iter().filter(|(key, _)| key.contains('*')) {
        let key = key.to_lowercase();
        let Some((prefix, suffix)) = key.split_once('*') else { continue };
        if lower.len() >= prefix.len() + suffix.len() && lower.starts_with(prefix) && lower.ends_with(suffix) {
            let candidate = value.replacen('*', &lower[prefix.len()..lower.len() - suffix.len()], 1);
            return if candidate.to_lowercase().contains("tempartshader01.bgsm") { stripped.to_string() } else { candidate };
        }
    }
    stripped.to_string()
}

fn read_material(dirs: &[PathBuf], name: &str) -> Option<Vec<u8>> {
    if name.contains('*') {
        return None;
    }
    let path = if name.to_lowercase().contains("materials\\") { name.to_string() } else { format!("Materials\\{name}") };
    let asset = asset_source::resolve(dirs, &path)?;
    asset_source::read(dirs, &asset).ok()
}

fn apply_material_header(shape: &mut ShapeDesc, header: &BaseHeader) {
    shape.texture_clamp_mode = 2 * u32::from(header.tile_u) + u32::from(header.tile_v);
    shape.uv_scale = [header.u_scale, header.v_scale];
    shape.uv_offset = [header.u_offset, header.v_offset];
}

fn apply_decal(shape: &mut ShapeDesc, header: &BaseHeader) {
    if (header.decal || header.decal_nofade) && !shape.flags.contains(ShapeFlags::IS_PASSTHRU) {
        shape.flags |= ShapeFlags::IS_DECAL;
    }
}

fn apply_bgsm(shape: &mut ShapeDesc, material: &BgsmData) {
    let diffuse = clean_texture(&material.DiffuseTexture);
    if diffuse.is_empty() {
        return;
    }
    shape.textures[0] = diffuse.to_string();
    let normal = clean_texture(&material.NormalTexture);
    if !normal.is_empty() {
        shape.textures[1] = normal.to_string();
    }
    let smooth_spec = clean_texture(&material.SmoothSpecTexture);
    let specular = material.SpecularTexture.as_deref().map_or("", clean_texture);
    if !smooth_spec.is_empty() {
        shape.textures[7] = smooth_spec.to_string();
    } else if !specular.is_empty() {
        shape.textures[7] = specular.to_string();
    }
    let greyscale = clean_texture(&material.GreyscaleTexture);
    if !greyscale.is_empty() {
        shape.textures[3] = greyscale.to_string();
    }
    let header = &material.header;
    apply_material_header(shape, header);
    shape.flags.set(ShapeFlags::IS_ALPHA, header.alpha_test);
    shape.flags.set(ShapeFlags::IS_DOUBLE_SIDED, header.two_sided);
    shape.flags.set(ShapeFlags::IS_GREYSCALE_TO_PALETTE, header.grayscale_to_palette_color);
    shape.grayscale_to_palette_scale = material.GrayscaleToPaletteScale;
    shape.alpha_threshold = header.alpha_test_ref;
    shape.backlight_power = material.BackLightPower.unwrap_or(0.0);
    (shape.specular_strength, shape.smoothness) = bgsm_specular_pair(material);
    let greyscale_dds = has_dds(&shape.textures[3]);
    if !greyscale_dds {
        shape.flags.remove(ShapeFlags::IS_GREYSCALE_TO_PALETTE);
    }
    if !shape.flags.contains(ShapeFlags::IS_GREYSCALE_TO_PALETTE) {
        shape.grayscale_to_palette_scale = 1.0;
    }
    if !greyscale_dds {
        shape.flags.remove(ShapeFlags::IS_GREYSCALE_TO_ALPHA);
    }
    apply_decal(shape, header);
}

fn apply_bgem(shape: &mut ShapeDesc, material: &BgemData) {
    for (slot, texture) in [(0, &material.BaseTexture), (1, &material.NormalTexture), (3, &material.GrayscaleTexture)] {
        let texture = clean_texture(texture);
        if !texture.is_empty() {
            shape.textures[slot] = texture.to_string();
        }
    }
    let header = &material.header;
    apply_material_header(shape, header);
    shape.flags.set(ShapeFlags::IS_DOUBLE_SIDED, header.two_sided);
    if has_dds(&shape.textures[3]) {
        shape.flags.set(ShapeFlags::IS_GREYSCALE_TO_PALETTE, header.grayscale_to_palette_color);
    }
    shape.alpha_threshold = header.alpha_test_ref;
    let alpha_flags = 0x1000
        | u32::from(header.alpha_blend_mode0)
        | header.alpha_blend_mode1.wrapping_mul(2)
        | header.alpha_blend_mode2.wrapping_mul(32)
        | if header.alpha_test { 512 } else { 0 };
    shape.alpha_flags = alpha_flags as u16;
    shape.flags.set(ShapeFlags::IS_ALPHA, header.alpha_blend_mode0 != 0 || header.alpha_test);
    if !has_dds(&shape.textures[3]) {
        shape.flags.remove(ShapeFlags::IS_GREYSCALE_TO_PALETTE);
    }
    apply_decal(shape, header);
}

fn local_matrix(block: &NifBlock) -> Mat4 {
    let rows = rotation_rows(block.get_field("Rotation"));
    let translation = read_vec3(block.get_field("Translation")).unwrap_or([0.0; 3]);
    let mut m = identity4();
    for i in 0..3 {
        for j in 0..3 {
            m[i][j] = rows[j][i] as f32;
        }
        m[i][3] = translation[i];
    }
    m
}

fn mul4(a: &Mat4, b: &Mat4) -> Mat4 {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..4).fold(0.0f32, |sum, k| sum + a[i][k] * b[k][j])))
}

fn mul3(a: &Mat3, b: &Mat3) -> Mat3 {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..3).fold(0.0f32, |sum, k| sum + a[i][k] * b[k][j])))
}

fn read_number(value: Option<&NifValue>) -> Option<f32> {
    match value? {
        NifValue::Float(v) => Some(*v as f32),
        NifValue::Int(v) => Some(*v as f32),
        NifValue::UInt(v) => Some(*v as f32),
        _ => None,
    }
}

fn read_unsigned(value: Option<&NifValue>) -> Option<u64> {
    match value? {
        NifValue::UInt(v) => Some(*v),
        NifValue::Int(v) if *v >= 0 => Some(*v as u64),
        NifValue::Ref(v) if *v >= 0 => Some(*v as u64),
        _ => None,
    }
}

fn read_ref(value: Option<&NifValue>) -> i32 {
    match value {
        Some(NifValue::Ref(v)) => *v,
        Some(NifValue::Int(v)) => *v as i32,
        Some(NifValue::UInt(v)) => *v as i32,
        _ => -1,
    }
}

fn read_string(value: Option<&NifValue>) -> String {
    match value {
        Some(NifValue::String(s)) => s.trim_end_matches('\0').to_string(),
        _ => String::new(),
    }
}

fn read_vec3(value: Option<&NifValue>) -> Option<[f32; 3]> {
    match value? {
        NifValue::Vec3(v) => Some(*v),
        NifValue::Struct(fields) => Some(["x", "y", "z"].map(|key| read_number(fields.get(key)).unwrap_or(0.0))),
        _ => None,
    }
}

fn read_uv(value: Option<&NifValue>) -> Option<[f32; 2]> {
    match value? {
        NifValue::Struct(fields) => Some(["u", "v"].map(|key| read_number(fields.get(key)).unwrap_or(0.0))),
        NifValue::Vec3(v) => Some([v[0], v[1]]),
        _ => None,
    }
}

fn read_color4(value: Option<&NifValue>) -> Option<[f32; 4]> {
    match value? {
        NifValue::Color4(v) => Some(*v),
        NifValue::Struct(fields) => Some(["r", "g", "b", "a"].map(|key| read_number(fields.get(key)).unwrap_or(1.0))),
        _ => None,
    }
}

fn read_triangle(value: &NifValue) -> Option<[u32; 3]> {
    let corners = match value {
        NifValue::Struct(fields) => [fields.get("v1"), fields.get("v2"), fields.get("v3")],
        NifValue::Array(items) if items.len() == 3 => [Some(&items[0]), Some(&items[1]), Some(&items[2])],
        _ => return None,
    };
    let [a, b, c] = corners.map(read_unsigned);
    Some([a? as u32, b? as u32, c? as u32])
}

fn read_triangles(value: Option<&NifValue>) -> Vec<[u32; 3]> {
    array(value).iter().filter_map(read_triangle).collect()
}

fn read_strips(data: &NifBlock) -> Vec<[u32; 3]> {
    let points_of = |items: &[NifValue]| -> Vec<u32> { items.iter().filter_map(|p| read_unsigned(Some(p))).map(|p| p as u32).collect() };
    let strips: Vec<Vec<u32>> = match data.get_field("Points") {
        Some(NifValue::Array(items)) if items.iter().all(|item| matches!(item, NifValue::Array(_))) => {
            items.iter().map(|item| points_of(array(Some(item)))).collect()
        }
        Some(NifValue::Array(items)) => {
            let mut start = 0usize;
            array(data.get_field("Strip Lengths"))
                .iter()
                .filter_map(|length| read_unsigned(Some(length)))
                .map(|length| {
                    let end = start.saturating_add(usize::try_from(length).unwrap_or(usize::MAX)).min(items.len());
                    let run = points_of(&items[start..end]);
                    start = end;
                    run
                })
                .collect()
        }
        _ => Vec::new(),
    };
    let mut triangles = Vec::new();
    for strip in &strips {
        for (i, window) in strip.windows(3).enumerate() {
            let [a, b, c] = [window[0], window[1], window[2]];
            if a == b || b == c || a == c {
                continue;
            }
            triangles.push(if i % 2 == 0 { [a, b, c] } else { [b, a, c] });
        }
    }
    triangles
}

fn clean_name(name: &str) -> String {
    name.replace("\\n", "").replace("\\r", "").trim().to_string()
}

fn clean_texture(texture: &str) -> &str {
    texture.trim_end_matches('\0').trim()
}

fn alnum_lower(text: &str) -> String {
    text.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect()
}

fn has_dds(texture: &str) -> bool {
    texture.to_lowercase().contains(".dds")
}

fn strip_data_prefix(path: &str) -> &str {
    let lower = path.to_lowercase();
    match lower.rfind("data\\").or_else(|| lower.rfind("data/")) {
        Some(at) => path.get(at + 5..).unwrap_or(""),
        None => path,
    }
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;

    use super::*;
    use crate::game::Game;
    use crate::input::{RefInput, WorldspaceInput, identity_part_transform};
    use crate::progress::LodPaths;
    use crate::settings::LodSettings;

    fn stat(model: &str) -> RefInput {
        RefInput {
            ref_id: "00000001".into(),
            ref_flags: 0,
            enable_parent: 0,
            cell: (0, 0),
            pos: [0.0; 3],
            rot: [0.0; 3],
            scale: 1.0,
            color: 0.0,
            alpha_threshold: 0,
            is_billboard: false,
            is_grass: false,
            base_name: String::new(),
            base_flags: 0,
            material_name: String::new(),
            full_model: String::new(),
            lod_models: [Some(model.into()), None, None, None],
            part_transform: identity_part_transform(),
            part_scale: 1.0,
            material_swap: BTreeMap::new(),
            hideable_by_id: true,
        }
    }

    fn with_ctx<R>(data_dirs: Vec<PathBuf>, f: impl FnOnce(&QuadCtx) -> R) -> R {
        let world = WorldspaceInput::from_cells("W", Vec::new());
        let settings = LodSettings::fo4_default();
        let game = Game::fo4();
        let paths = LodPaths { data_dirs, output_dir: PathBuf::new(), source_data_dir: None };
        f(&QuadCtx { world: &world, settings: &settings, game: &game, paths: &paths, level: 4 })
    }

    fn fields<const N: usize>(entries: [(&str, NifValue); N]) -> IndexMap<String, NifValue> {
        entries.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    fn xyz(v: [f64; 3]) -> NifValue {
        NifValue::Struct(fields([("x", NifValue::Float(v[0])), ("y", NifValue::Float(v[1])), ("z", NifValue::Float(v[2]))]))
    }

    fn add_child(nif: &mut NifFile, parent: usize, child: usize) {
        let Some(NifValue::Array(children)) = nif.blocks[parent].get_field_mut("Children") else { panic!("no Children") };
        children.push(NifValue::Ref(child as i32));
        let count = children.len() as u64;
        nif.blocks[parent].set_field("Num Children", NifValue::UInt(count));
    }

    /// A BSTriShape with one triangle over the given vertices, under `parent`.
    fn add_tri_shape(nif: &mut NifFile, parent: usize, vertices: &[[f64; 3]]) -> usize {
        let vertex_data = vertices
            .iter()
            .map(|&v| {
                NifValue::Struct(fields([
                    ("Vertex", xyz(v)),
                    ("UV", NifValue::Struct(fields([("u", NifValue::Float(0.5)), ("v", NifValue::Float(0.5))]))),
                ]))
            })
            .collect();
        let triangle =
            NifValue::Struct(fields([("v1", NifValue::UInt(0)), ("v2", NifValue::UInt(1)), ("v3", NifValue::UInt(2))]));
        let shape = nif.add_block(
            "BSTriShape",
            Some(fields([
                ("Name", NifValue::String("Shape".into())),
                ("Flags", NifValue::UInt(0)),
                ("Skin", NifValue::Ref(-1)),
                ("Shader Property", NifValue::Ref(-1)),
                ("Alpha Property", NifValue::Ref(-1)),
                ("Vertex Data", NifValue::Array(vertex_data)),
                ("Triangles", NifValue::Array(vec![triangle])),
                ("Vertex Desc", NifValue::UInt(0x403 << 44)),
                ("Num Vertices", NifValue::UInt(vertices.len() as u64)),
                ("Num Triangles", NifValue::UInt(1)),
            ])),
        );
        add_child(nif, parent, shape);
        shape
    }

    fn add_node(nif: &mut NifFile, parent: usize, name: &str) -> usize {
        let node = nif.add_block(
            "NiNode",
            Some(fields([
                ("Name", NifValue::String(name.into())),
                ("Flags", NifValue::UInt(0)),
                ("Children", NifValue::Array(Vec::new())),
            ])),
        );
        add_child(nif, parent, node);
        node
    }

    fn root_nif() -> NifFile {
        let mut nif = NifFile::new("fo4");
        nif.blocks[0].type_name = "NiNode".into();
        nif
    }

    fn place(shape: &ShapeDesc, v: [f32; 3]) -> [f32; 3] {
        let t = shape.node_transform;
        std::array::from_fn(|i| (0..3).map(|j| t[i][j] * shape.node_scale * v[j]).sum::<f32>() + t[i][3])
    }

    #[test]
    fn struct_rotation_uses_engine_order() {
        let mut nif = root_nif();
        let c = [2203.92578125, -3900.850341796875, 320.0472106933594];
        let shape = add_tri_shape(&mut nif, 0, &[c, [c[0] + 1.0, c[1], c[2]], [c[0], c[1] + 1.0, c[2]]]);
        let m = |v: f64| NifValue::Float(v);
        let rotation = fields([
            ("m11", m(0.8170986771583557)),
            ("m12", m(-1.014886397143755e-8)),
            ("m13", m(-0.5764978528022766)),
            ("m21", m(0.5764978528022766)),
            ("m22", m(0.0)),
            ("m23", m(0.8170986175537109)),
            ("m31", m(-1.014886397143755e-8)),
            ("m32", m(-1.0)),
            ("m33", m(0.0)),
        ]);
        nif.blocks[shape].set_field("Rotation", NifValue::Struct(rotation));
        nif.blocks[shape].set_field("Translation", xyz([1511.524658203125, -1144.7725830078125, 3829.483154296875]));
        nif.blocks[shape].set_field("Scale", NifValue::Float(1.0));
        let stat = stat("Meshes\\LOD\\Generated\\FO3\\STAT\\052191_LOD_0.nif");
        let shapes = with_ctx(Vec::new(), |ctx| iterate_nif(&nif, &stat, 0, ctx));
        assert_eq!(shapes.len(), 1);
        let p = place(&shapes[0], [c[0] as f32, c[1] as f32, c[2] as f32]);
        for (got, want) in p.iter().zip([1063.52, -1464.82, -628.45]) {
            assert!((got - want).abs() < 0.5, "{p:?}");
        }
    }

    #[test]
    fn node_transforms_accumulate_parent_first() {
        let mut nif = root_nif();
        let a = add_node(&mut nif, 0, "A");
        nif.blocks[a].set_field("Rotation", NifValue::Matrix33([[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]]));
        nif.blocks[a].set_field("Translation", NifValue::Vec3([100.0, 0.0, 0.0]));
        nif.blocks[a].set_field("Scale", NifValue::Float(1.0));
        let b = add_node(&mut nif, a, "B");
        nif.blocks[b].set_field("Translation", NifValue::Vec3([0.0, 10.0, 0.0]));
        add_tri_shape(&mut nif, b, &[[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]);
        let shapes = with_ctx(Vec::new(), |ctx| iterate_nif(&nif, &stat("LOD\\x.nif"), 0, ctx));
        assert_eq!(shapes.len(), 1);
        let t = shapes[0].node_transform;
        let rotation: Vec<[f32; 3]> = t[..3].iter().map(|row| [row[0], row[1], row[2]]).collect();
        assert_eq!(rotation, vec![[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]]);
        let translation = [t[0][3], t[1][3], t[2][3]];
        for (got, want) in translation.iter().zip([90.0, 0.0, 0.0]) {
            assert!((got - want).abs() < 1e-4, "{translation:?}");
        }
    }

    #[test]
    fn editor_marker_and_hidden_nodes_give_nothing() {
        let mut nif = root_nif();
        let marker = add_node(&mut nif, 0, "EditorMarker");
        add_tri_shape(&mut nif, marker, &[[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]);
        let hidden = add_node(&mut nif, 0, "Hidden");
        nif.blocks[hidden].set_field("Flags", NifValue::UInt(1));
        add_tri_shape(&mut nif, hidden, &[[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]);
        let shapes = with_ctx(Vec::new(), |ctx| iterate_nif(&nif, &stat("LOD\\x.nif"), 0, ctx));
        assert!(shapes.is_empty());
    }

    #[test]
    fn fade_node_transform_only_counts_for_lod_models() {
        let mut nif = NifFile::new("fo4");
        nif.blocks[0].set_field("Translation", NifValue::Vec3([5.0, 0.0, 0.0]));
        nif.blocks[0].set_field("Scale", NifValue::Float(2.0));
        let shape = add_tri_shape(&mut nif, 0, &[[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]);
        nif.blocks[shape].set_field("Translation", NifValue::Vec3([1.0, 0.0, 0.0]));
        let lod = with_ctx(Vec::new(), |ctx| iterate_nif(&nif, &stat("LOD\\x.nif"), 0, ctx));
        let full = with_ctx(Vec::new(), |ctx| iterate_nif(&nif, &stat("Meshes\\x.nif"), 0, ctx));
        assert_eq!((lod[0].node_transform[0][3], lod[0].node_scale), (7.0, 2.0));
        assert_eq!((full[0].node_transform[0][3], full[0].node_scale), (2.0, 2.0));
    }

    #[test]
    fn strips_alternate_winding_and_skip_degenerates() {
        let mut nif = NifFile::new("fo4");
        let points = |p: &[u64]| NifValue::Array(p.iter().map(|&i| NifValue::UInt(i)).collect());
        let data = nif.add_block("NiTriStripsData", Some(fields([("Points", NifValue::Array(vec![points(&[0, 1, 2, 2, 3, 4])]))])));
        assert_eq!(read_strips(&nif.blocks[data]), vec![[0, 1, 2], [3, 2, 4]]);
        nif.blocks[data].set_field("Points", points(&[0, 1, 2, 3, 9, 9]));
        nif.blocks[data].set_field("Strip Lengths", NifValue::Array(vec![NifValue::UInt(4), NifValue::UInt(9)]));
        assert_eq!(read_strips(&nif.blocks[data]), vec![[0, 1, 2], [2, 1, 3]]);
    }

    #[test]
    fn material_swap_rules() {
        let swaps: BTreeMap<String, String> = [
            ("materials\\a.bgsm", "materials\\b.bgsm"),
            ("materials\\rock*.bgsm", "materials\\stone*.bgsm"),
            ("materials\\temp*.bgsm", "materials\\tempartshader01.bgsm"),
            ("materials\\x*", "materials\\fixed.bgsm"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(swap_material("data\\materials\\a.bgsm", &swaps), "materials\\b.bgsm");
        assert_eq!(swap_material("materials\\rock01.bgsm", &swaps), "materials\\stone01.bgsm");
        assert_eq!(swap_material("materials\\temp01.bgsm", &swaps), "materials\\temp01.bgsm");
        assert_eq!(swap_material("materials\\xy.bgsm", &swaps), "materials\\fixed.bgsm");
        assert_eq!(swap_material("materials\\other.bgsm", &swaps), "materials\\other.bgsm");
        assert_eq!(strip_data_prefix("textures\\metadata\\x.dds"), "x.dds");
        assert_eq!(strip_data_prefix("Data/Textures/A.dds"), "Textures/A.dds");
    }

    fn bare_shape() -> ShapeDesc {
        let mut nif = root_nif();
        add_tri_shape(&mut nif, 0, &[[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]);
        with_ctx(Vec::new(), |ctx| iterate_nif(&nif, &stat("LOD\\x.nif"), 0, ctx)).remove(0)
    }

    #[test]
    fn bgsm_specular_falls_back_and_squares() {
        let mut material = BgsmData {
            DiffuseTexture: "textures\\trees\\pine_d.dds".into(),
            SmoothSpecTexture: " \0".into(),
            SpecularTexture: Some("textures\\trees\\pine_r.dds\0".into()),
            ..Default::default()
        };
        let mut shape = bare_shape();
        apply_bgsm(&mut shape, &material);
        assert_eq!(shape.textures[7], "textures\\trees\\pine_r.dds");

        material.SmoothSpecTexture = "textures\\trees\\pine_explicit_s.dds\0".into();
        material.SpecularEnabled = true;
        material.SpecularMult = 0.5;
        material.Smoothness = 0.7;
        apply_bgsm(&mut shape, &material);
        assert_eq!(shape.textures[7], "textures\\trees\\pine_explicit_s.dds");
        assert_eq!(shape.specular_strength, 0.25);
        assert!((shape.smoothness - 0.49).abs() < 1e-6);
        material.SpecularEnabled = false;
        assert_eq!(bgsm_specular_pair(&material).0, 0.0);
    }

    #[test]
    fn bgem_packs_alpha_flags() {
        let mut material = BgemData::default();
        material.header.alpha_blend_mode0 = 1;
        material.header.alpha_blend_mode1 = 6;
        material.header.alpha_blend_mode2 = 7;
        material.header.alpha_test = true;
        let mut shape = bare_shape();
        apply_bgem(&mut shape, &material);
        assert_eq!(shape.alpha_flags, (0x1000 | 1 | 12 | 224 | 512) as u16);
        assert!(shape.flags.contains(ShapeFlags::IS_ALPHA));
    }

    #[test]
    fn cached_and_unretained_agree_and_mnam_paths_get_meshes_root() {
        let dir = tempfile::tempdir().unwrap();
        let mut nif = root_nif();
        add_tri_shape(&mut nif, 0, &[[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]);
        let path = dir.path().join("meshes/dlc03/lod/architecture/foo/bar01_lod.nif");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, nif.to_bytes().unwrap()).unwrap();
        let mnam = stat("DLC03\\LOD\\Architecture\\Foo\\Bar01_LOD.nif");
        let summary = |shapes: Vec<ShapeDesc>| -> Vec<_> {
            shapes.into_iter().map(|s| (s.name, s.textures, s.geometry.vertices, s.geometry.uvcoords, s.geometry.triangles)).collect()
        };
        let (cached, unretained) = with_ctx(vec![dir.path().to_path_buf()], |ctx| {
            (parse_nif(&mnam, 0, ctx).unwrap(), parse_nif_unretained(&mnam, 0, ctx).unwrap())
        });
        clear_nif_cache();
        assert_eq!(cached.len(), 1);
        assert_eq!(summary(cached), summary(unretained));
        let missing = with_ctx(vec![dir.path().to_path_buf()], |ctx| parse_nif(&stat("LOD\\none.nif"), 0, ctx));
        assert_eq!(missing.err().unwrap().to_string(), "LOD model not found in data_dirs: LOD\\none.nif");
    }
}
