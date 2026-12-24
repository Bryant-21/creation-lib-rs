//! Generic validation fixes that need no guess about asset intent, and the Starfield external
//! geometry notice (Python `creation_lib.nif.validation.fix_validation_issues` /
//! `validate_external_geometry`).

use std::collections::HashSet;

use crate::model::{NifFile, NifValue};
use crate::operations::access::{array, field, field_mut, field_num, triangle, vec3_value};
use crate::schema::SCHEMA;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalGeometryIssue {
    pub block_id: usize,
    pub message: String,
    pub field: &'static str,
}

pub fn validate_external_geometry(nif: &NifFile) -> Vec<ExternalGeometryIssue> {
    let mut issues = Vec::new();
    for block in nif.blocks.iter().filter(|b| b.type_name == "BSGeometry") {
        for entry in array(block.get_field("Meshes")) {
            let Some(NifValue::String(path)) = field(entry, "Mesh").and_then(|m| field(m, "Mesh Path")) else { continue };
            if !path.is_empty() {
                issues.push(ExternalGeometryIssue {
                    block_id: block.block_id,
                    message: format!("Starfield external geometry: {path} (placeholder rendered -- full parsing not yet supported)"),
                    field: "Meshes",
                });
            }
        }
    }
    issues
}

/// Out-of-range refs -> -1, degenerate triangles dropped, normals renormalised, duplicate names
/// suffixed `_2`, `_3`; returns how many things changed.
pub fn fix_validation_issues(nif: &mut NifFile) -> usize {
    fix_broken_refs(nif) + fix_degenerate_tris(nif) + fix_unnormalized_normals(nif) + fix_duplicate_names(nif)
}

fn is_tri_shape(type_name: &str) -> bool {
    SCHEMA.is_subtype_of(type_name, "BSTriShape")
}

fn fix_broken_refs(nif: &mut NifFile) -> usize {
    let count = nif.blocks.len() as i32;
    let mut fixed = 0;
    for block in &mut nif.blocks {
        for value in block.fields.values_mut() {
            if let NifValue::Ref(r) = value
                && *r >= count
            {
                *r = -1;
                fixed += 1;
            }
        }
    }
    fixed
}

fn fix_degenerate_tris(nif: &mut NifFile) -> usize {
    let mut fixed = 0;
    for block in nif.blocks.iter_mut().filter(|b| is_tri_shape(&b.type_name)) {
        let triangles = array(block.get_field("Triangles"));
        let clean: Vec<NifValue> = triangles.iter().filter(|t| triangle(t).is_none_or(|[a, b, c]| a != b && b != c && a != c)).cloned().collect();
        let removed = triangles.len() - clean.len();
        if removed > 0 {
            block.set_field("Num Triangles", NifValue::UInt(clean.len() as u64));
            block.set_field("Triangles", NifValue::Array(clean));
            fixed += removed;
        }
    }
    fixed
}

fn fix_unnormalized_normals(nif: &mut NifFile) -> usize {
    let mut fixed = 0;
    for block in nif.blocks.iter_mut().filter(|b| is_tri_shape(&b.type_name)) {
        let Some(NifValue::Array(vertices)) = block.get_field_mut("Vertex Data") else { continue };
        for vd in vertices.iter_mut() {
            let Some(n @ NifValue::Struct(_)) = field_mut(vd, "Normal") else { continue };
            let [x, y, z] = ["x", "y", "z"].map(|k| field_num(n, k).unwrap_or(0.0));
            let length = (x * x + y * y + z * z).sqrt();
            if length > 1e-8 && (length - 1.0).abs() > 0.01 {
                *n = vec3_value([x / length, y / length, z / length]);
                fixed += 1;
            }
        }
    }
    fixed
}

fn name_text(value: Option<&NifValue>) -> Option<String> {
    let text = match value? {
        NifValue::String(s) | NifValue::Char(s) => s.clone(),
        NifValue::Array(chars) => chars.iter().filter_map(|c| if let NifValue::Char(s) | NifValue::String(s) = c { Some(s.as_str()) } else { None }).collect(),
        _ => return None,
    };
    (!text.replace('\0', "").trim().is_empty()).then_some(text)
}

fn fix_duplicate_names(nif: &mut NifFile) -> usize {
    let mut used = HashSet::new();
    let mut fixed = 0;
    for block in &mut nif.blocks {
        let Some(name) = name_text(block.get_field("Name")) else { continue };
        if used.insert(name.clone()) {
            continue;
        }
        let candidate = (2..).map(|i| format!("{name}_{i}")).find(|c| !used.contains(c)).expect("unbounded");
        block.set_field("Name", NifValue::String(candidate.clone()));
        used.insert(candidate);
        fixed += 1;
    }
    fixed
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;

    use super::*;

    fn st(entries: &[(&str, NifValue)]) -> NifValue {
        NifValue::Struct(entries.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect::<IndexMap<_, _>>())
    }

    fn tri(a: u64, b: u64, c: u64) -> NifValue {
        st(&[("v1", NifValue::UInt(a)), ("v2", NifValue::UInt(b)), ("v3", NifValue::UInt(c))])
    }

    #[test]
    fn fixes_refs_normals_triangles_and_names() {
        let mut nif = NifFile::new("fo4");
        nif.blocks[0].set_field("Name", NifValue::String("SharedName".into()));
        let a = nif.add_block("BSTriShape", None);
        let b = nif.add_block("BSTriShape", None);
        let shape = &mut nif.blocks[a];
        shape.set_field("Name", NifValue::String("SharedName".into()));
        shape.set_field("Vertex Data", NifValue::Array(vec![st(&[("Normal", vec3_value([2.0, 0.0, 0.0]))])]));
        shape.set_field("Triangles", NifValue::Array(vec![tri(0, 0, 1), tri(0, 1, 2)]));
        shape.set_field("Skin", NifValue::Ref(99));
        nif.blocks[b].set_field("Name", NifValue::String("SharedName".into()));

        assert_eq!(fix_validation_issues(&mut nif), 5);
        let shape = &nif.blocks[a];
        let normal = field(&array(shape.get_field("Vertex Data"))[0], "Normal").unwrap();
        assert_eq!(["x", "y", "z"].map(|k| field_num(normal, k).unwrap()), [1.0, 0.0, 0.0]);
        assert_eq!(shape.get_field("Triangles"), Some(&NifValue::Array(vec![tri(0, 1, 2)])));
        assert_eq!(shape.get_field("Num Triangles"), Some(&NifValue::UInt(1)));
        assert_eq!(shape.get_field("Skin"), Some(&NifValue::Ref(-1)));
        assert_eq!(shape.get_field("Name"), Some(&NifValue::String("SharedName_2".into())));
        assert_eq!(nif.blocks[b].get_field("Name"), Some(&NifValue::String("SharedName_3".into())));
        assert_eq!(fix_validation_issues(&mut nif), 0, "idempotent");
    }

    #[test]
    fn external_geometry_warns_per_mesh_path() {
        let mut nif = NifFile::new("starfield");
        let g = nif.add_block("BSGeometry", None);
        let mesh = |path: &str| st(&[("Mesh", st(&[("Mesh Path", NifValue::String(path.into()))]))]);
        nif.blocks[g].set_field("Meshes", NifValue::Array(vec![mesh("abc\\def"), mesh("")]));
        let issues = validate_external_geometry(&nif);
        assert_eq!(issues.len(), 1);
        assert_eq!((issues[0].block_id, issues[0].field), (g, "Meshes"));
        assert!(issues[0].message.starts_with("Starfield external geometry: abc\\def"));
    }
}
