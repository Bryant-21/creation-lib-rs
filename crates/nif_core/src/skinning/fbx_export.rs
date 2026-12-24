//! NIF -> FBX export: extracts shapes, bones and weights from a
//! `NifFile` into `fbx_native`'s neutral scene and writes the binary FBX.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use fbx_native::{ExportBone, ExportScene, ExportShape, ExportSkin, FbxExportOptions};

use super::nif_access::{array, block_at, field_f64, int, is_subtype, mat_named, name_str, num, skin_ref_truthy_or, tri_verts, xyz};
use crate::model::{NifBlock, NifFile, NifValue};

const NODE_TYPES: [&str; 2] = ["NiNode", "BSFadeNode"];
const SKIN_TYPES: [&str; 3] = ["NiSkinInstance", "BSDismemberSkinInstance", "BSSkin::Instance"];
const SHADER_TYPES: [&str; 2] = ["BSLightingShaderProperty", "BSEffectShaderProperty"];

fn present(v: Option<&NifValue>) -> bool {
    matches!(v, Some(NifValue::Struct(_) | NifValue::Vec3(_)))
}

fn block_name(block: &NifBlock, fallback: &str) -> String {
    name_str(block).filter(|n| !n.is_empty()).map_or_else(|| fallback.to_owned(), str::to_owned)
}

/// Child block id of a `Children` entry: a bare ref or a `{block_id | Ref}` dict.
fn child_id(v: &NifValue) -> i64 {
    match v {
        NifValue::Struct(s) => s.get("block_id").or_else(|| s.get("Ref")).and_then(int).unwrap_or(-1),
        other => int(other).unwrap_or(-1),
    }
}

fn children(block: &NifBlock) -> Vec<i64> {
    array(block.get_field("Children")).iter().map(child_id).collect()
}

fn parent_of(nif: &NifFile, id: i64) -> Option<usize> {
    nif.blocks.iter().find(|b| NODE_TYPES.contains(&b.type_name.as_str()) && children(b).contains(&id)).map(|b| b.block_id)
}

fn collect_bone_ids(nif: &NifFile) -> HashSet<i64> {
    let mut ids = HashSet::new();
    for block in nif.blocks.iter().filter(|b| SKIN_TYPES.contains(&b.type_name.as_str())) {
        for bone in array(block.get_field("Bones")).iter().filter_map(int).filter(|b| *b >= 0) {
            ids.insert(bone);
            let mut at = bone;
            while let Some(parent) = parent_of(nif, at) {
                if !ids.insert(parent as i64) {
                    break;
                }
                at = parent as i64;
            }
        }
    }
    ids
}

fn rotation(block: &NifBlock) -> Option<[[f64; 3]; 3]> {
    let rot = block.get_field("Rotation").filter(|r| matches!(r, NifValue::Matrix33(_) | NifValue::Struct(_)))?;
    Some(std::array::from_fn(|i| std::array::from_fn(|j| mat_named(Some(rot), i + 1, j + 1, f64::from(u8::from(i == j))))))
}

type Trs = (Option<[f64; 3]>, Option<[[f64; 3]; 3]>, Option<f64>);

fn transform(block: &NifBlock) -> Trs {
    let t = block.get_field("Translation").filter(|t| present(Some(*t))).map(|t| xyz(Some(t)));
    (t, rotation(block), block.get_field("Scale").and_then(num))
}

fn bones(nif: &NifFile) -> Vec<ExportBone> {
    let bone_ids = collect_bone_ids(nif);
    let mut out: Vec<ExportBone> = Vec::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    for block in nif.blocks.iter().filter(|b| NODE_TYPES.contains(&b.type_name.as_str())) {
        if !bone_ids.contains(&(block.block_id as i64)) && block.block_id != 0 {
            continue;
        }
        let name = block_name(block, &format!("Bone_{}", block.block_id));
        if by_name.contains_key(&name) {
            continue;
        }
        let (translation, rotation, scale) = transform(block);
        by_name.insert(name.clone(), out.len());
        out.push(ExportBone { name, parent: None, translation, rotation, scale });
    }
    let mut attached = HashSet::new();
    for block in nif.blocks.iter().filter(|b| NODE_TYPES.contains(&b.type_name.as_str())) {
        let Some(&parent) = by_name.get(&block_name(block, &format!("Bone_{}", block.block_id))) else { continue };
        for child in children(block).into_iter().filter(|c| bone_ids.contains(c)) {
            let Some(child_block) = block_at(nif, child) else { continue };
            let Some(&index) = by_name.get(&block_name(child_block, &format!("Bone_{child}"))) else { continue };
            if attached.insert(index) {
                out[index].parent = Some(parent);
            }
        }
    }
    out
}

fn material_name(nif: &NifFile, shape: &NifBlock) -> String {
    for key in ["Properties", "BS Properties"] {
        for prop in array(shape.get_field(key)).iter().map(child_id).filter(|p| *p >= 0) {
            if let Some(p) = block_at(nif, prop).filter(|p| SHADER_TYPES.contains(&p.type_name.as_str())) {
                return name_str(p).unwrap_or("").to_owned();
            }
        }
    }
    String::new()
}

fn skin(nif: &NifFile, shape: &NifBlock, vertex_data: &[NifValue]) -> Option<ExportSkin> {
    let skin_block = block_at(nif, skin_ref_truthy_or(shape)?)?;
    let bone_names: Vec<String> = array(skin_block.get_field("Bones"))
        .iter()
        .enumerate()
        .map(|(i, r)| match int(r).filter(|b| *b >= 0) {
            Some(id) => block_at(nif, id).map_or_else(|| format!("Bone_{id}"), |b| block_name(b, &format!("Bone_{id}"))),
            None => format!("Bone_{i}"),
        })
        .collect();
    if bone_names.is_empty() {
        return None;
    }
    let weights = vertex_data
        .iter()
        .map(|vd| {
            let NifValue::Struct(vd) = vd else { return Vec::new() };
            let list = array(vd.get("Bone Weights").or_else(|| vd.get("BoneWeights")));
            let indices = array(vd.get("Bone Indices"));
            let mut out = Vec::new();
            if matches!(list.first(), Some(NifValue::Struct(_))) {
                for entry in list {
                    let NifValue::Struct(e) = entry else { continue };
                    let index = e.get("index").or_else(|| e.get("Index")).and_then(int).unwrap_or(0);
                    let weight = e.get("weight").or_else(|| e.get("Weight")).and_then(num).unwrap_or(0.0);
                    out.push((index as usize, weight as f32));
                }
            } else {
                for (j, w) in list.iter().take(4).enumerate() {
                    if let (Some(w), Some(i)) = (num(w).filter(|w| *w > 0.0), indices.get(j).and_then(int)) {
                        out.push((i as usize, w as f32));
                    }
                }
            }
            out
        })
        .collect();
    Some(ExportSkin { bone_names, weights })
}

fn shape(nif: &NifFile, block: &NifBlock) -> Option<ExportShape> {
    let vertex_data = array(block.get_field("Vertex Data"));
    let triangles: Vec<[u32; 3]> = array(block.get_field("Triangles")).iter().filter_map(tri_verts).map(|t| t.map(|v| v as u32)).collect();
    if vertex_data.is_empty() || triangles.is_empty() {
        return None;
    }
    let field = |vd: &NifValue, key: &str| match vd {
        NifValue::Struct(s) => s.get(key).filter(|v| present(Some(v))).cloned(),
        _ => None,
    };
    let narrow = |v: [f64; 3]| v.map(|c| c as f32);
    let vertices = vertex_data.iter().map(|vd| narrow(xyz(field(vd, "Vertex").as_ref()))).collect();
    let normals = vertex_data.iter().any(|vd| field(vd, "Normal").is_some()).then(|| {
        vertex_data.iter().map(|vd| field(vd, "Normal").map_or([0.0, 0.0, 1.0], |n| narrow(xyz(Some(&n))))).collect()
    });
    let uvs = vertex_data.iter().any(|vd| field(vd, "UV").is_some()).then(|| {
        vertex_data
            .iter()
            .map(|vd| {
                let uv = field(vd, "UV");
                [field_f64(uv.as_ref(), "u", 0.0) as f32, field_f64(uv.as_ref(), "v", 0.0) as f32]
            })
            .collect()
    });
    let name = block_name(block, &format!("Shape_{}", block.block_id));
    let (translation, rotation, scale) = transform(block);
    let material = Some(material_name(nif, block)).filter(|m| !m.is_empty()).unwrap_or_else(|| format!("{name}_mat"));
    Some(ExportShape {
        skin: skin(nif, block, vertex_data),
        name,
        vertices,
        normals,
        uvs,
        triangles,
        translation,
        rotation,
        scale,
        material_name: material,
    })
}

pub fn nif_to_export_scene(nif: &NifFile, options: &FbxExportOptions) -> ExportScene {
    ExportScene {
        bones: if options.include_skeleton { bones(nif) } else { Vec::new() },
        shapes: nif.blocks.iter().filter(|b| is_subtype(&b.type_name, "BSTriShape")).filter_map(|b| shape(nif, b)).collect(),
    }
}

pub fn export_nif_to_fbx(nif: &NifFile, output_path: &Path, options: &FbxExportOptions) -> Result<(), fbx_native::FbxError> {
    fbx_native::write_fbx_file(&nif_to_export_scene(nif, options), *options, output_path)
}
