use super::access::{array, field, field_num, ref_id, vec3_lenient, vec3_value};
use super::OperationResult;
use crate::model::{NifFile, NifValue};
use crate::schema::SCHEMA;

/// Recomputes each bone's bounding sphere from the vertices weighted to it. Weights are read as `{index, weight}` entries of
/// a vertex `Bone Weights` list, so vertices whose weights are plain floats (FO4 layout) never match a bone.
pub fn fix_bone_bounds(nif: &mut NifFile, block_id: usize) -> OperationResult {
    let Some(block) = nif.get_block(block_id) else {
        return OperationResult::fail(format!("Block {block_id} not found"));
    };
    let skin_id = match block.get_field("Skin") {
        Some(skin) if ref_id(skin) >= 0 => ref_id(skin) as usize,
        _ => return OperationResult::fail(format!("Block {block_id} has no skin instance")),
    };
    let Some(skin_block) = nif.get_block(skin_id) else {
        return OperationResult::fail("Skin instance block not found");
    };
    let bone_data_id = match skin_block.get_field("Bone Data") {
        Some(data) if ref_id(data) >= 0 => ref_id(data) as usize,
        _ => return OperationResult::fail("No bone data block referenced"),
    };
    if nif.get_block(bone_data_id).is_none() {
        return OperationResult::fail("Bone data block not found");
    }
    let vertex_data = array(block.get_field("Vertex Data"));
    if vertex_data.is_empty() {
        return OperationResult::fail("No vertex data on shape");
    }
    let positions: Vec<[f64; 3]> = vertex_data
        .iter()
        .map(|vd| vec3_lenient(field(vd, "Vertex")))
        .collect();
    let weighted_bone = |vd: &NifValue, bone: usize| -> bool {
        let weights = field(vd, "Bone Weights").or_else(|| field(vd, "BoneWeights"));
        array(weights).iter().any(|bw| {
            let index = field_num(bw, "index").or_else(|| field_num(bw, "Index")).unwrap_or(-1.0);
            let weight = field_num(bw, "weight").or_else(|| field_num(bw, "Weight")).unwrap_or(0.0);
            index as i64 == bone as i64 && weight > 0.0
        })
    };

    let mut bone_list = array(nif.blocks[bone_data_id].get_field("Bone List")).to_vec();
    let mut fixed = 0;
    for (bone, info) in bone_list.iter_mut().enumerate() {
        if !matches!(info, NifValue::Struct(_)) {
            continue;
        }
        let points: Vec<[f64; 3]> = vertex_data
            .iter()
            .zip(&positions)
            .filter(|(vd, _)| weighted_bone(vd, bone))
            .map(|(_, p)| *p)
            .collect();
        if points.is_empty() {
            continue;
        }
        let n = points.len() as f64;
        let center = [
            points.iter().map(|p| p[0]).sum::<f64>() / n,
            points.iter().map(|p| p[1]).sum::<f64>() / n,
            points.iter().map(|p| p[2]).sum::<f64>() / n,
        ];
        let radius = points
            .iter()
            .map(|p| {
                let d = [p[0] - center[0], p[1] - center[1], p[2] - center[2]];
                ((d[0] * d[0] + d[1] * d[1]) + d[2] * d[2]).sqrt()
            })
            .fold(0.0, f64::max);
        if let NifValue::Struct(fields) = info {
            fields.insert("Bounding Sphere Offset".into(), vec3_value(center));
            fields.insert("Bounding Sphere Radius".into(), NifValue::Float(radius));
        }
        fixed += 1;
    }
    let mut modified = Vec::new();
    if fixed > 0 {
        nif.blocks[bone_data_id].set_field("Bone List", NifValue::Array(bone_list));
        modified.push(bone_data_id);
    }
    OperationResult::ok(format!("Fixed bounds for {fixed} bone(s)"), modified)
}

pub fn mirror_skeleton(nif: &mut NifFile, axis: &str) -> OperationResult {
    let axis_name = match axis.to_lowercase().as_str() {
        "x" => "x",
        "y" => "y",
        "z" => "z",
        _ => {
            return OperationResult::fail(format!("Invalid axis: {axis} (must be x, y, or z)"));
        }
    };
    let mut modified = Vec::new();
    for block in &mut nif.blocks {
        if !SCHEMA.is_subtype_of(&block.type_name, "NiNode") {
            continue;
        }
        if !matches!(block.get_field("Name"), Some(NifValue::String(s)) if !s.is_empty()) {
            continue;
        }
        let component = (axis_name.as_bytes()[0] - b'x') as usize;
        let mirrored = match block.get_field_mut("Translation") {
            Some(translation @ NifValue::Struct(_)) => {
                let old = field_num(translation, axis_name).unwrap_or(0.0);
                if old.abs() > 1e-6 {
                    if let NifValue::Struct(fields) = translation {
                        fields.insert(axis_name.into(), NifValue::Float(-old));
                    }
                    true
                } else {
                    false
                }
            }
            Some(NifValue::Vec3(v)) if v[component].abs() > 1e-6 => {
                v[component] = -v[component];
                true
            }
            _ => false,
        };
        if mirrored {
            modified.push(block.block_id);
        }
    }
    OperationResult::ok(
        format!("Mirrored {} bone(s) across {axis} axis", modified.len()),
        modified,
    )
}
