//! Structural checks on a loaded NIF session (`modkit nif validate <session>`): block structure and skin weights.
//! [`crate::validation`] is the per-file rule engine for `modkit nif validate <path>`.

use crate::model::{NifBlock, NifFile, NifValue};
use crate::schema::SCHEMA;
use crate::skinning::nif_access::{array, int, num, ref_id, tri_verts, truthy, xyz};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Info,
}

impl Severity {
    pub fn lowercase(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub severity: Severity,
    pub block_id: i64,
    pub message: String,
    pub field: String,
}

#[derive(Debug, Clone)]
pub struct SessionReport {
    pub block_count: usize,
    pub root_blocks: Vec<i32>,
    pub issues: Vec<Issue>,
}

const TEXTURE_FIELD_NAMES: [&str; 9] = [
    "Source Texture",
    "Normal Texture",
    "Greyscale Texture",
    "Env Map Texture",
    "Env Mask Texture",
    "Reflectance Texture",
    "Lighting Texture",
    "Diffuse Texture",
    "Specular Texture",
];

fn bare(name: &str) -> &str {
    name.split_once(':').map_or(name, |(head, _)| head)
}

struct Issues(Vec<Issue>);

impl Issues {
    fn push(&mut self, severity: Severity, block_id: i64, message: impl Into<String>, field: &str) {
        self.0.push(Issue { severity, block_id, message: message.into(), field: field.into() });
    }
}

pub fn validate_nif(nif: &NifFile) -> SessionReport {
    let mut issues = Issues(Vec::new());
    let block_count = nif.blocks.len();
    if block_count == 0 {
        issues.push(Severity::Error, -1, "NIF has no blocks", "");
    }
    let header_count = nif.header.num_blocks as usize;
    if header_count != 0 && header_count != block_count {
        issues.push(
            Severity::Warning,
            -1,
            format!("header num_blocks is {header_count}, loaded block count is {block_count}"),
            "num_blocks",
        );
    }
    let roots: Vec<i32> = if nif.header.footer_roots.is_empty() && block_count > 0 {
        vec![0]
    } else {
        nif.header.footer_roots.clone()
    };
    for &root in &roots {
        if root < 0 || root as usize >= block_count {
            issues.push(Severity::Error, root.into(), format!("footer root {root} is out of range"), "footer_roots");
        }
    }

    check_block_ids(nif, &mut issues);
    check_unknown_block_types(nif, &mut issues);
    check_broken_refs(nif, &mut issues);
    check_orphaned_blocks(nif, &roots, &mut issues);
    check_missing_shaders(nif, &mut issues);
    check_degenerate_tris(nif, &mut issues);
    check_unnormalized_normals(nif, &mut issues);
    check_duplicate_names(nif, &mut issues);
    check_external_geometry(nif, &mut issues);
    check_material_blocks(nif, &mut issues);
    SessionReport { block_count, root_blocks: roots, issues: issues.0 }
}

fn has_text(value: Option<&NifValue>) -> bool {
    matches!(value, Some(NifValue::String(s)) if !s.replace('\0', "").trim().is_empty())
}

fn is_absolute_asset_path(value: &str) -> bool {
    let normalized = value.replace('/', "\\");
    let b = normalized.as_bytes();
    (b.len() >= 3 && b[1] == b':' && b[2] == b'\\') || normalized.starts_with('\\')
}

fn is_bstrishape(block: &NifBlock) -> bool {
    SCHEMA.is_subtype_of(&block.type_name, "BSTriShape")
}

fn check_block_ids(nif: &NifFile, issues: &mut Issues) {
    for (idx, block) in nif.blocks.iter().enumerate() {
        if block.block_id != idx {
            issues.push(
                Severity::Warning,
                block.block_id as i64,
                format!("block id {} does not match loaded index {idx}", block.block_id),
                "",
            );
        }
    }
}

fn check_unknown_block_types(nif: &NifFile, issues: &mut Issues) {
    for block in &nif.blocks {
        if SCHEMA.get_niobject(&block.type_name).is_none() && SCHEMA.get_struct(&block.type_name).is_none() {
            issues.push(Severity::Warning, block.block_id as i64, format!("unknown block type {}", block.type_name), "");
        }
    }
}

fn check_broken_refs(nif: &NifFile, issues: &mut Issues) {
    let block_count = nif.blocks.len() as i64;
    for block in &nif.blocks {
        for (name, refs) in block.get_all_ref_fields(&SCHEMA) {
            for r in refs.into_iter().filter(|r| i64::from(*r) >= block_count) {
                issues.push(Severity::Error, block.block_id as i64, format!("references missing block {r}"), &name);
            }
        }
    }
}

fn check_orphaned_blocks(nif: &NifFile, roots: &[i32], issues: &mut Issues) {
    let count = nif.blocks.len() as i64;
    let in_range = |r: i32| (0..count).contains(&i64::from(r));
    let mut referenced: HashSet<i32> = roots.iter().copied().filter(|r| in_range(*r)).collect();
    for block in &nif.blocks {
        referenced.extend(block.get_refs(&SCHEMA).into_iter().filter(|r| in_range(*r)));
    }
    for block in &nif.blocks {
        if !referenced.contains(&(block.block_id as i32)) {
            issues.push(
                Severity::Warning,
                block.block_id as i64,
                format!("Orphaned block: {} (not referenced by any other block)", block.type_name),
                "",
            );
        }
    }
}

fn check_missing_shaders(nif: &NifFile, issues: &mut Issues) {
    for block in nif.blocks.iter().filter(|b| is_bstrishape(b)) {
        let has_shader = match block.get_field("Shader Property") {
            Some(NifValue::Ref(r)) => *r >= 0,
            Some(NifValue::Int(i)) => *i >= 0,
            Some(NifValue::UInt(_) | NifValue::Bool(_)) => true,
            _ => false,
        };
        if !has_shader {
            issues.push(Severity::Warning, block.block_id as i64, "Shape has no shader property", "Shader Property");
        }
    }
}

fn check_degenerate_tris(nif: &NifFile, issues: &mut Issues) {
    for block in nif.blocks.iter().filter(|b| is_bstrishape(b)) {
        let degenerate = array(block.get_field("Triangles"))
            .iter()
            .filter(|t| matches!(t, NifValue::Struct(_)))
            .filter_map(tri_verts)
            .filter(|[a, b, c]| a == b || b == c || a == c)
            .count();
        if degenerate > 0 {
            issues.push(Severity::Warning, block.block_id as i64, format!("{degenerate} degenerate triangle(s)"), "Triangles");
        }
    }
}

fn check_unnormalized_normals(nif: &NifFile, issues: &mut Issues) {
    for block in nif.blocks.iter().filter(|b| is_bstrishape(b)) {
        let bad = array(block.get_field("Vertex Data"))
            .iter()
            .filter_map(|vd| match vd {
                NifValue::Struct(fields) => fields.get("Normal"),
                _ => None,
            })
            .filter(|normal| truthy(Some(normal)))
            .filter(|normal| {
                let [x, y, z] = xyz(Some(normal));
                ((x * x + y * y + z * z).powf(0.5) - 1.0).abs() > 0.01
            })
            .count();
        if bad > 0 {
            issues.push(Severity::Info, block.block_id as i64, format!("{bad} unnormalized normal(s)"), "Vertex Data");
        }
    }
}

fn check_duplicate_names(nif: &NifFile, issues: &mut Issues) {
    let mut names: HashMap<String, usize> = HashMap::new();
    for block in &nif.blocks {
        let name = match block.get_field("Name") {
            Some(NifValue::String(s)) => s.clone(),
            Some(NifValue::Array(chars)) => chars
                .iter()
                .map(|c| match c {
                    NifValue::String(s) | NifValue::Char(s) => s.clone(),
                    other => num(other).map(|f| f.to_string()).unwrap_or_default(),
                })
                .collect(),
            _ => continue,
        };
        if name.replace('\0', "").trim().is_empty() {
            continue;
        }
        match names.get(&name) {
            Some(first) => issues.push(
                Severity::Info,
                block.block_id as i64,
                format!("Duplicate name \"{name}\" (also block {first})"),
                "Name",
            ),
            None => {
                names.insert(name, block.block_id);
            }
        }
    }
}

fn check_external_geometry(nif: &NifFile, issues: &mut Issues) {
    for block in nif.blocks.iter().filter(|b| b.type_name == "BSGeometry") {
        for entry in array(block.get_field("Meshes")) {
            let NifValue::Struct(entry) = entry else { continue };
            let Some(NifValue::Struct(mesh)) = entry.get("Mesh") else { continue };
            if let Some(NifValue::String(path)) = mesh.get("Mesh Path").filter(|v| truthy(Some(v))) {
                issues.push(
                    Severity::Warning,
                    block.block_id as i64,
                    format!("Starfield external geometry: {path} (placeholder rendered -- full parsing not yet supported)"),
                    "Meshes",
                );
            }
        }
    }
}

fn check_material_blocks(nif: &NifFile, issues: &mut Issues) {
    for block in &nif.blocks {
        check_absolute_texture_paths(block, issues);
        match block.type_name.as_str() {
            "BSEffectShaderProperty" => check_effect_shader(block, issues),
            "BSLightingShaderProperty" => check_lighting_shader(nif, block, issues),
            _ => {}
        }
    }
}

fn check_absolute_texture_paths(block: &NifBlock, issues: &mut Issues) {
    let id = block.block_id as i64;
    for (name, value) in &block.fields {
        let bare_name = bare(name);
        match value {
            NifValue::String(path) if TEXTURE_FIELD_NAMES.contains(&bare_name) && is_absolute_asset_path(path) => {
                issues.push(Severity::Warning, id, format!("absolute asset path should be Data-relative: {path}"), bare_name);
            }
            NifValue::Array(textures) if bare_name == "Textures" => {
                for (idx, texture) in textures.iter().enumerate() {
                    if let NifValue::String(path) = texture
                        && is_absolute_asset_path(path)
                    {
                        issues.push(
                            Severity::Warning,
                            id,
                            format!("absolute asset path should be Data-relative: {path}"),
                            &format!("{bare_name}[{idx}]"),
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

fn check_effect_shader(block: &NifBlock, issues: &mut Issues) {
    let id = block.block_id as i64;
    if !has_text(block.get_field("Name")) && !has_text(block.get_field("Source Texture")) {
        issues.push(
            Severity::Warning,
            id,
            "inline BSEffectShaderProperty has no material name and no source texture",
            "Source Texture",
        );
    }
    let env_texture = block.get_field("Env Map Texture");
    let flags = block.get_field("Shader Flags 1").filter(|v| truthy(Some(v)));
    let flags_are_int = flags.is_none_or(|v| !matches!(v, NifValue::Array(_)));
    let has_env_flag = match flags {
        Some(NifValue::Array(names)) => names.iter().any(|n| matches!(n, NifValue::String(s) if s == "Environment_Mapping")),
        Some(v) => int(v).is_some_and(|f| f & (1 << 7) != 0),
        None => false,
    };
    if has_env_flag && !has_text(env_texture) {
        issues.push(Severity::Warning, id, "Environment_Mapping flag is set but Env Map Texture is empty", "Env Map Texture");
    } else if has_text(env_texture) && flags_are_int && !has_env_flag {
        issues.push(Severity::Warning, id, "Env Map Texture is set but Environment_Mapping flag is not set", "Shader Flags 1");
    }
}

fn check_lighting_shader(nif: &NifFile, block: &NifBlock, issues: &mut Issues) {
    let Some(texset) = ref_id(block.get_field("Texture Set")).filter(|r| *r >= 0) else { return };
    let id = block.block_id as i64;
    match usize::try_from(texset).ok().and_then(|i| nif.get_block(i)) {
        None => issues.push(Severity::Warning, id, format!("Texture Set references missing block {texset}"), "Texture Set"),
        Some(target) if target.type_name != "BSShaderTextureSet" => issues.push(
            Severity::Warning,
            id,
            format!("Texture Set references block {texset} ({}), expected BSShaderTextureSet", target.type_name),
            "Texture Set",
        ),
        Some(_) => {}
    }
}
