//! Per-shape skin extraction and weight validation on the native vertex layout (`Bone Weights` floats
//! plus `Bone Indices`), shared by `nif auto-skin|transfer|partitions|normalize` and `nif validate --shape`.
//! Reads `{index, weight}` entries, which native files do not carry.

use super::reference_body::get_skin_bone_names;
use super::{SkinData, np_sum_f32};
use crate::model::{NifBlock, NifFile, NifValue};
use crate::schema::SCHEMA;
use serde_json::{Map, Value, json};

fn num(value: Option<&NifValue>) -> f64 {
    match value {
        Some(NifValue::Float(f)) => *f,
        Some(NifValue::Int(i)) => *i as f64,
        Some(NifValue::UInt(u)) => *u as f64,
        Some(NifValue::Bool(b)) => f64::from(u8::from(*b)),
        _ => 0.0,
    }
}

fn component(value: Option<&NifValue>, key: &str, position: usize) -> f64 {
    match value {
        Some(NifValue::Struct(fields)) => num(fields.get(key)),
        Some(NifValue::Vec3(v)) => v.get(position).map_or(0.0, |x| f64::from(*x)),
        _ => 0.0,
    }
}

pub fn find_shape(nif: &NifFile, shape_id: i64) -> Result<usize, String> {
    let block = usize::try_from(shape_id).ok().and_then(|id| nif.get_block(id));
    let Some(block) = block else { return Err(format!("Block {shape_id} not found")) };
    if !SCHEMA.is_subtype_of(&block.type_name, "BSTriShape") {
        return Err(format!("Block {shape_id} is '{}', expected BSTriShape or subtype", block.type_name));
    }
    Ok(block.block_id)
}

pub fn extract(nif: &NifFile, block: &NifBlock) -> Result<SkinData, String> {
    let vertex_data = match block.get_field("Vertex Data") {
        Some(NifValue::Array(items)) if !items.is_empty() => items,
        _ => return Err(format!("Shape block {} has no Vertex Data", block.block_id)),
    };
    let count = vertex_data.len();
    let mut sd = SkinData::empty(4);
    sd.vertices = Vec::with_capacity(count);
    sd.normals = vec![[0.0; 3]; count];
    sd.uvs = vec![[0.0; 2]; count];
    sd.weights = vec![vec![0.0; 4]; count];
    sd.bone_indices = vec![vec![0; 4]; count];
    for (i, vertex) in vertex_data.iter().enumerate() {
        let NifValue::Struct(fields) = vertex else {
            sd.vertices.push([0.0; 3]);
            continue;
        };
        let position = fields.get("Vertex");
        sd.vertices.push([
            component(position, "x", 0) as f32,
            component(position, "y", 1) as f32,
            component(position, "z", 2) as f32,
        ]);
        if let Some(normal) = fields.get("Normal") {
            sd.normals[i] = [component(Some(normal), "x", 0) as f32, component(Some(normal), "y", 1) as f32, component(Some(normal), "z", 2) as f32];
        }
        if let Some(NifValue::Struct(uv)) = fields.get("UV") {
            sd.uvs[i] = [num(uv.get("u")) as f32, num(uv.get("v")) as f32];
        }
        let weights = fields.get("Bone Weights").or_else(|| fields.get("BoneWeights"));
        let indices = match fields.get("Bone Indices") {
            Some(NifValue::Array(items)) => items.as_slice(),
            _ => &[],
        };
        if let Some(NifValue::Array(entries)) = weights {
            for (j, entry) in entries.iter().take(4).enumerate() {
                match entry {
                    NifValue::Struct(e) => {
                        sd.bone_indices[i][j] = num(e.get("index").or_else(|| e.get("Index"))) as i32;
                        sd.weights[i][j] = num(e.get("weight").or_else(|| e.get("Weight"))) as f32;
                    }
                    other => {
                        sd.weights[i][j] = num(Some(other)) as f32;
                        sd.bone_indices[i][j] = num(indices.get(j)) as i32;
                    }
                }
            }
        }
    }
    sd.bone_names = get_skin_bone_names(nif, block);
    if let Some(NifValue::Array(triangles)) = block.get_field("Triangles") {
        for triangle in triangles {
            match triangle {
                NifValue::Struct(t) => {
                    let pick = |lower: &str, upper: &str| num(t.get(lower).or_else(|| t.get(upper))) as u32;
                    sd.triangles.push([pick("v1", "V1"), pick("v2", "V2"), pick("v3", "V3")]);
                }
                NifValue::Array(t) if t.len() >= 3 => {
                    sd.triangles.push([num(t.first()) as u32, num(t.get(1)) as u32, num(t.get(2)) as u32]);
                }
                _ => {}
            }
        }
    }
    sd.segment_ids = vec![-1; sd.triangles.len()];
    Ok(sd)
}

pub fn validate_weights(nif: &NifFile, shape_id: i64) -> Result<Value, String> {
    let block_id = find_shape(nif, shape_id)?;
    let sd = extract(nif, &nif.blocks[block_id])?;
    let sums: Vec<f32> = sd.weights.iter().map(|row| np_sum_f32(row)).collect();
    let unnormalized: Vec<usize> = (0..sums.len()).filter(|i| (sums[*i] - 1.0).abs() > 0.01).collect();
    let mut issues = Map::new();
    issues.insert("total_vertices".into(), json!(sd.num_vertices()));
    issues.insert("total_triangles".into(), json!(sd.num_triangles()));
    issues.insert("total_bones".into(), json!(sd.bone_names.len()));
    issues.insert("unnormalized_vertices".into(), json!(unnormalized.len()));
    if !unnormalized.is_empty() {
        let samples: Vec<Value> =
            unnormalized.iter().take(10).map(|i| json!({"vertex": i, "weight_sum": f64::from(sums[*i])})).collect();
        issues.insert("unnormalized_samples".into(), Value::Array(samples));
    }
    let zero = sums.iter().filter(|s| **s < 1e-6).count();
    let over_limit = sd.weights.iter().filter(|row| row.iter().filter(|w| **w > 0.0).count() > 4).count();
    issues.insert("zero_weight_vertices".into(), json!(zero));
    issues.insert("over_limit_vertices".into(), json!(over_limit));
    issues.insert("unassigned_partitions".into(), json!(sd.segment_ids.iter().filter(|p| **p < 0).count()));
    issues.insert("valid".into(), json!(unnormalized.is_empty() && zero == 0 && over_limit == 0));
    Ok(Value::Object(issues))
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;

    fn vertex(weights: &[f64]) -> NifValue {
        let entries = weights
            .iter()
            .enumerate()
            .map(|(i, w)| {
                NifValue::Struct(IndexMap::from([
                    ("index".to_string(), NifValue::UInt(i as u64)),
                    ("weight".to_string(), NifValue::Float(*w)),
                ]))
            })
            .collect();
        NifValue::Struct(IndexMap::from([("Bone Weights".to_string(), NifValue::Array(entries))]))
    }

    #[test]
    fn dict_style_weights_are_summed_in_f32() {
        let mut nif = NifFile::new("fo4");
        let shape = nif.add_block(
            "BSTriShape",
            Some(IndexMap::from([(
                "Vertex Data".to_string(),
                NifValue::Array(vec![vertex(&[0.5, 0.25]), vertex(&[0.5, 0.5]), vertex(&[])]),
            )])),
        );
        let report = validate_weights(&nif, shape as i64).unwrap();
        assert_eq!(report["unnormalized_samples"], serde_json::json!([{"vertex": 0, "weight_sum": 0.75}, {"vertex": 2, "weight_sum": 0.0}]));
        assert_eq!(report["zero_weight_vertices"], 1);
        assert_eq!(report["valid"], false);
    }
}
