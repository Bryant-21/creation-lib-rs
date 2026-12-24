//! FO4 mesh-emitter data: a `NiPSysMeshEmitter` emits from its BSTriShape's `BSPositionData` extra data (half floats:
//! positions xyz per vertex, normals xyz per vertex, then the triangle indices as raw u16 bits). Skyrim SE keeps the same
//! payload inline (`Particle Data Size`), which FO4 has no field for.

use std::collections::BTreeSet;

use crate::model::{NifFile, NifValue};
use crate::schema::SCHEMA;

fn xyz(value: Option<&NifValue>) -> Option<[f64; 3]> {
    match value? {
        NifValue::Vec3(v) => Some(v.map(f64::from)),
        NifValue::Struct(fields) => {
            let f = |k: &str| match fields.get(k) {
                Some(NifValue::Float(x)) => Some(*x),
                Some(v) => Some(v.as_i64() as f64),
                None => None,
            };
            Some([f("x")?, f("y")?, f("z")?])
        }
        _ => None,
    }
}

fn refs(value: Option<&NifValue>) -> Vec<usize> {
    match value {
        Some(NifValue::Array(items)) => items.iter().filter_map(|v| match v {
            NifValue::Ref(r) if *r >= 0 => Some(*r as usize),
            _ => None,
        }).collect(),
        _ => Vec::new(),
    }
}

fn position_data(nif: &NifFile, shape: usize) -> Option<Vec<NifValue>> {
    let block = nif.blocks.get(shape)?;
    let Some(NifValue::Array(vertices)) = block.get_field("Vertex Data") else { return None };
    let Some(NifValue::Array(triangles)) = block.get_field("Triangles") else { return None };
    let field = |v: &NifValue, k: &str| match v {
        NifValue::Struct(fields) => fields.get(k).cloned(),
        _ => None,
    };
    let mut positions = Vec::with_capacity(vertices.len() * 3);
    let mut normals = Vec::with_capacity(vertices.len() * 3);
    for v in vertices {
        positions.extend(xyz(field(v, "Vertex").as_ref())?.map(NifValue::Float));
        normals.extend(xyz(field(v, "Normal").as_ref()).unwrap_or([0.0, 0.0, 1.0]).map(NifValue::Float));
    }
    let mut out = positions;
    out.extend(normals);
    for t in triangles {
        for k in ["v1", "v2", "v3"] {
            out.push(NifValue::UInt(field(t, k).map_or(0, |v| v.as_i64() as u64)));
        }
    }
    Some(out)
}

pub fn add_fo4_mesh_emitter_data(nif: &mut NifFile) -> usize {
    let shapes: BTreeSet<usize> = nif
        .blocks
        .iter()
        .filter(|b| SCHEMA.is_subtype_of(&b.type_name, "NiPSysMeshEmitter"))
        .flat_map(|b| refs(b.get_field("Emitter Meshes")))
        .collect();
    let mut changed = 0;
    for shape in shapes {
        if nif.blocks.get(shape).is_none_or(|b| b.type_name != "BSTriShape") {
            continue;
        }
        let extras = refs(nif.blocks[shape].get_field("Extra Data List"));
        if extras.iter().any(|&e| nif.blocks.get(e).is_some_and(|b| b.type_name == "BSPositionData")) {
            continue;
        }
        let Some(data) = position_data(nif, shape) else { continue };
        let mut fields = indexmap::IndexMap::new();
        fields.insert("Name".to_string(), NifValue::String("BSPosData".into()));
        fields.insert("Num Data".to_string(), NifValue::UInt(data.len() as u64));
        fields.insert("Data".to_string(), NifValue::Array(data));
        let id = nif.add_block("BSPositionData", Some(fields));
        let block = &mut nif.blocks[shape];
        let mut list: Vec<NifValue> = extras.iter().map(|&e| NifValue::Ref(e as i32)).collect();
        list.push(NifValue::Ref(id as i32));
        block.set_field("Num Extra Data List", NifValue::UInt(list.len() as u64));
        block.set_field("Extra Data List", NifValue::Array(list));
        changed += 1;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;

    fn st(pairs: &[(&str, NifValue)]) -> NifValue {
        NifValue::Struct(pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<IndexMap<_, _>>())
    }

    #[test]
    fn mesh_emitter_shapes_get_vanilla_layout_position_data() {
        let mut nif = NifFile::default();
        let shape = nif.add_block("BSTriShape", None);
        let p = |x: f64, y: f64, z: f64| st(&[("x", NifValue::Float(x)), ("y", NifValue::Float(y)), ("z", NifValue::Float(z))]);
        let vertex = |x| st(&[("Vertex", p(x, 0.0, 1.0)), ("Normal", p(0.0, 0.0, 1.0))]);
        nif.blocks[shape].set_field("Vertex Data", NifValue::Array(vec![vertex(1.0), vertex(2.0), vertex(3.0)]));
        nif.blocks[shape].set_field("Triangles", NifValue::Array(vec![st(&[("v1", NifValue::UInt(0)), ("v2", NifValue::UInt(1)), ("v3", NifValue::UInt(2))])]));
        let emitter = nif.add_block("NiPSysMeshEmitter", None);
        nif.blocks[emitter].set_field("Emitter Meshes", NifValue::Array(vec![NifValue::Ref(shape as i32)]));
        assert_eq!(add_fo4_mesh_emitter_data(&mut nif), 1);
        assert_eq!(add_fo4_mesh_emitter_data(&mut nif), 0, "idempotent");
        let data = nif.blocks.iter().find(|b| b.type_name == "BSPositionData").unwrap();
        let Some(NifValue::Array(values)) = data.get_field("Data") else { panic!() };
        // 3 vertices x 6 + 1 triangle x 3.
        assert_eq!(values.len(), 21);
        assert_eq!(values[3], NifValue::Float(2.0));
        assert_eq!(values[18..], [NifValue::UInt(0), NifValue::UInt(1), NifValue::UInt(2)]);
    }
}
