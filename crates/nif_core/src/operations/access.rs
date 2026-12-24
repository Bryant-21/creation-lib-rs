//! Tolerant readers and canonical writers for NIF field values. The reader produces `Struct { x, y, z }` style values;
//! compact variants (`Vec3`, `Matrix33`, ...) are accepted on input.

use indexmap::IndexMap;

use crate::model::{NifBlock, NifFile, NifValue};

pub fn num(value: &NifValue) -> Option<f64> {
    match value {
        NifValue::Float(v) => Some(*v),
        NifValue::Int(v) => Some(*v as f64),
        NifValue::UInt(v) => Some(*v as f64),
        NifValue::Bool(v) => Some(if *v { 1.0 } else { 0.0 }),
        _ => None,
    }
}

pub fn field<'a>(value: &'a NifValue, name: &str) -> Option<&'a NifValue> {
    match value {
        NifValue::Struct(fields) => fields.get(name),
        _ => None,
    }
}

pub fn field_mut<'a>(value: &'a mut NifValue, name: &str) -> Option<&'a mut NifValue> {
    match value {
        NifValue::Struct(fields) => fields.get_mut(name),
        _ => None,
    }
}

pub fn field_num(value: &NifValue, name: &str) -> Option<f64> {
    field(value, name).and_then(num)
}

pub fn array(value: Option<&NifValue>) -> &[NifValue] {
    match value {
        Some(NifValue::Array(items)) => items,
        _ => &[],
    }
}

/// `Struct { x, y, z }`, `Vec3`/`Vec4` (xyz) or `Color3`, widened to `f64`.
pub fn vec3(value: &NifValue) -> Option<[f64; 3]> {
    match value {
        NifValue::Vec3(v) | NifValue::Color3(v) => Some([v[0] as f64, v[1] as f64, v[2] as f64]),
        NifValue::Vec4(v) => Some([v[0] as f64, v[1] as f64, v[2] as f64]),
        NifValue::Struct(_) => Some([
            field_num(value, "x")?,
            field_num(value, "y")?,
            field_num(value, "z")?,
        ]),
        _ => None,
    }
}

/// Missing components read as zero.
pub fn vec3_lenient(value: Option<&NifValue>) -> [f64; 3] {
    match value {
        Some(NifValue::Struct(_)) => {
            let v = value.unwrap();
            [
                field_num(v, "x").unwrap_or(0.0),
                field_num(v, "y").unwrap_or(0.0),
                field_num(v, "z").unwrap_or(0.0),
            ]
        }
        Some(other) => vec3(other).unwrap_or([0.0; 3]),
        None => [0.0; 3],
    }
}

/// `rows[i][j] == m{i+1}{j+1}`.
pub fn rotation_rows(value: Option<&NifValue>) -> [[f64; 3]; 3] {
    let identity = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    match value {
        Some(NifValue::Matrix33(m)) => {
            let mut rows = [[0.0; 3]; 3];
            for (col, column) in m.iter().enumerate() {
                for (row, v) in column.iter().enumerate() {
                    rows[row][col] = *v as f64;
                }
            }
            rows
        }
        Some(value @ NifValue::Struct(_)) => {
            let mut rows = identity;
            for (i, row) in rows.iter_mut().enumerate() {
                for (j, cell) in row.iter_mut().enumerate() {
                    *cell = field_num(value, &format!("m{}{}", i + 1, j + 1)).unwrap_or(*cell);
                }
            }
            rows
        }
        Some(NifValue::Array(rows)) if rows.len() == 3 => {
            let mut out = identity;
            for (i, row) in rows.iter().enumerate() {
                if let NifValue::Array(cells) = row {
                    for (j, cell) in cells.iter().take(3).enumerate() {
                        out[i][j] = num(cell).unwrap_or(out[i][j]);
                    }
                }
            }
            out
        }
        _ => identity,
    }
}

pub fn ref_id(value: &NifValue) -> i32 {
    match value {
        NifValue::Ref(v) => *v,
        NifValue::Int(v) => i32::try_from(*v).unwrap_or(-1),
        NifValue::UInt(v) => i32::try_from(*v).unwrap_or(-1),
        NifValue::Float(v) => *v as i32,
        NifValue::Struct(fields) => fields
            .get("value")
            .or_else(|| fields.get("Value"))
            .map(ref_id)
            .unwrap_or(-1),
        _ => -1,
    }
}

pub fn block_ref(block: &NifBlock, name: &str) -> Option<i32> {
    block.get_field(name).map(ref_id)
}

pub fn ref_list(value: Option<&NifValue>) -> Vec<i32> {
    array(value).iter().map(ref_id).collect()
}

pub fn index_sensitive_geometry_reason(nif: &NifFile, block: &NifBlock) -> Option<&'static str> {
    array(block.get_field("Extra Data List")).iter().find_map(|value| {
        let extra = nif.blocks.get(usize::try_from(ref_id(value)).ok()?)?;
        (extra.type_name == "NiBinaryExtraData"
            && matches!(extra.get_field("Name"), Some(NifValue::String(name)) if name.starts_with("F4FS_UnrealSurface_v")))
        .then_some("F4FS_UnrealSurface requires the original static, noninstanced full-shape draw and triangle index order")
    })
}

pub fn vec3_value(v: [f64; 3]) -> NifValue {
    structure([
        ("x", NifValue::Float(v[0])),
        ("y", NifValue::Float(v[1])),
        ("z", NifValue::Float(v[2])),
    ])
}

pub fn vec4_value(v: [f64; 4]) -> NifValue {
    structure([
        ("x", NifValue::Float(v[0])),
        ("y", NifValue::Float(v[1])),
        ("z", NifValue::Float(v[2])),
        ("w", NifValue::Float(v[3])),
    ])
}

pub fn rotation_value(rows: [[f64; 3]; 3]) -> NifValue {
    let mut fields = IndexMap::new();
    for (i, row) in rows.iter().enumerate() {
        for (j, cell) in row.iter().enumerate() {
            fields.insert(format!("m{}{}", i + 1, j + 1), NifValue::Float(*cell));
        }
    }
    NifValue::Struct(fields)
}

pub fn structure<const N: usize>(entries: [(&str, NifValue); N]) -> NifValue {
    NifValue::Struct(entries.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

pub fn triangle(value: &NifValue) -> Option<[i64; 3]> {
    match value {
        NifValue::Struct(_) => Some([
            field(value, "v1").map(NifValue::as_i64).unwrap_or(0),
            field(value, "v2").map(NifValue::as_i64).unwrap_or(0),
            field(value, "v3").map(NifValue::as_i64).unwrap_or(0),
        ]),
        NifValue::Array(items) if items.len() == 3 => {
            Some([items[0].as_i64(), items[1].as_i64(), items[2].as_i64()])
        }
        _ => None,
    }
}

pub fn triangle_value(t: [i64; 3]) -> NifValue {
    structure([
        ("v1", NifValue::UInt(t[0] as u64)),
        ("v2", NifValue::UInt(t[1] as u64)),
        ("v3", NifValue::UInt(t[2] as u64)),
    ])
}

pub fn string_field(block: &NifBlock, name: &str) -> String {
    match block.get_field(name) {
        Some(NifValue::String(s)) | Some(NifValue::Char(s)) => s.clone(),
        _ => String::new(),
    }
}

pub fn vertex_positions(block: &NifBlock) -> Option<Vec<[f32; 3]>> {
    let data = array(block.get_field("Vertex Data"));
    if data.is_empty() {
        return None;
    }
    Some(
        data.iter()
            .map(|vd| {
                let p = vec3_lenient(field(vd, "Vertex"));
                [p[0] as f32, p[1] as f32, p[2] as f32]
            })
            .collect(),
    )
}

pub fn triangle_indices(block: &NifBlock) -> Option<Vec<[i32; 3]>> {
    let tris = array(block.get_field("Triangles"));
    if tris.is_empty() {
        return None;
    }
    Some(
        tris.iter()
            .map(|t| {
                let t = triangle(t).unwrap_or([0; 3]);
                [t[0] as i32, t[1] as i32, t[2] as i32]
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_sensitive_geometry_is_attached_per_shape() {
        let mut nif = NifFile::new("fo4");
        let marked = nif.add_block("BSTriShape", None);
        let ordinary = nif.add_block("BSTriShape", None);
        let extra = nif.add_block("NiBinaryExtraData", None);
        nif.blocks[extra].set_field("Name", NifValue::String("F4FS_UnrealSurface_v1".into()));
        assert!(index_sensitive_geometry_reason(&nif, &nif.blocks[marked]).is_none());
        nif.blocks[marked].set_field("Extra Data List", NifValue::Array(vec![
            NifValue::Ref(-1), NifValue::Ref(i32::MAX), NifValue::Ref(extra as i32),
        ]));
        assert!(index_sensitive_geometry_reason(&nif, &nif.blocks[marked]).unwrap().contains("triangle index order"));
        assert!(index_sensitive_geometry_reason(&nif, &nif.blocks[ordinary]).is_none());
        nif.blocks[extra].set_field("Name", NifValue::String("F4FS_UnrealSurface_v2".into()));
        assert!(index_sensitive_geometry_reason(&nif, &nif.blocks[marked]).is_some());
        nif.blocks[extra].set_field("Name", NifValue::String("OtherPayload".into()));
        assert!(index_sensitive_geometry_reason(&nif, &nif.blocks[marked]).is_none());
    }
}
