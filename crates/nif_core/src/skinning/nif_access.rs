//! Python-dict-style accessors over `NifValue`, shared by the NIF-facing skinning code. Compound values arrive either as
//! structs (`x/y/z`, `m11..m33`) or as packed variants (`Vec3`, `Matrix33`); both are read the same way.

use crate::model::{NifBlock, NifFile, NifValue};

pub(crate) fn num(v: &NifValue) -> Option<f64> {
    match v {
        NifValue::Float(f) => Some(*f),
        NifValue::Int(i) => Some(*i as f64),
        NifValue::UInt(u) => Some(*u as f64),
        NifValue::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

/// Python `int(x)` on a numeric value (floats truncate).
pub(crate) fn int(v: &NifValue) -> Option<i64> {
    match v {
        NifValue::Ref(r) => Some(i64::from(*r)),
        NifValue::Float(f) => Some(*f as i64),
        other => num(other).map(|f| f as i64),
    }
}

pub(crate) fn field_f64(v: Option<&NifValue>, key: &str, default: f64) -> f64 {
    match v {
        Some(NifValue::Struct(s)) => s.get(key).and_then(num).unwrap_or(default),
        _ => default,
    }
}

pub(crate) fn field_int(v: Option<&NifValue>, key: &str, default: i64) -> i64 {
    match v {
        Some(NifValue::Struct(s)) => s.get(key).and_then(int).unwrap_or(default),
        _ => default,
    }
}

/// `x, y, z` of a vector-like value; missing components are 0.
pub(crate) fn xyz(v: Option<&NifValue>) -> [f64; 3] {
    match v {
        Some(NifValue::Vec3(a)) => [f64::from(a[0]), f64::from(a[1]), f64::from(a[2])],
        Some(NifValue::Struct(_)) => [field_f64(v, "x", 0.0), field_f64(v, "y", 0.0), field_f64(v, "z", 0.0)],
        _ => [0.0; 3],
    }
}

/// Matrix33 entry named `m{a}{b}` (1-based); the name is column-then-row, so it is `matrix[b - 1][a - 1]`.
pub(crate) fn mat_named(v: Option<&NifValue>, a: usize, b: usize, default: f64) -> f64 {
    match v {
        Some(NifValue::Matrix33(m)) => f64::from(m[b - 1][a - 1]),
        Some(NifValue::Struct(s)) => s.get(&format!("m{a}{b}")).and_then(num).unwrap_or(default),
        _ => default,
    }
}

/// Python truthiness of an optional field value (`None`, `0`, `0.0`, `""`, `[]`, `{}` are falsy).
pub(crate) fn truthy(v: Option<&NifValue>) -> bool {
    match v {
        None | Some(NifValue::Null) => false,
        Some(NifValue::Array(a)) => !a.is_empty(),
        Some(NifValue::Struct(s)) => !s.is_empty(),
        Some(NifValue::String(s) | NifValue::Char(s)) => !s.is_empty(),
        Some(NifValue::Bytes(b)) => !b.is_empty(),
        Some(NifValue::Ref(r)) => *r != 0,
        Some(other) => num(other).is_some_and(|f| f != 0.0),
    }
}

pub(crate) fn array(v: Option<&NifValue>) -> &[NifValue] {
    match v {
        Some(NifValue::Array(a)) => a,
        _ => &[],
    }
}

pub(crate) fn name_str(block: &NifBlock) -> Option<&str> {
    match block.get_field("Name") {
        Some(NifValue::String(s)) => Some(s),
        _ => None,
    }
}

/// Block id from a ref-like value; `None` when absent or not numeric.
pub(crate) fn ref_id(v: Option<&NifValue>) -> Option<i64> {
    v.and_then(|v| match v {
        NifValue::Ref(_) | NifValue::Int(_) | NifValue::UInt(_) | NifValue::Float(_) => int(v),
        _ => None,
    })
}

pub(crate) fn block_at(nif: &NifFile, id: i64) -> Option<&NifBlock> {
    usize::try_from(id).ok().and_then(|i| nif.get_block(i))
}

/// `(v1, v2, v3)` of a triangle given as `{v1,v2,v3}` / `{V1,V2,V3}` or a 3+ element array.
pub(crate) fn tri_verts(tri: &NifValue) -> Option<[i64; 3]> {
    match tri {
        NifValue::Struct(s) => {
            let pick = |lo: &str, up: &str| s.get(lo).or_else(|| s.get(up)).and_then(int).unwrap_or(0);
            Some([pick("v1", "V1"), pick("v2", "V2"), pick("v3", "V3")])
        }
        NifValue::Array(a) if a.len() >= 3 => Some([int(&a[0])?, int(&a[1])?, int(&a[2])?]),
        _ => None,
    }
}

pub(crate) fn is_subtype(type_name: &str, base: &str) -> bool {
    crate::schema::SCHEMA.is_subtype_of(type_name, base)
}

/// The shape's skin instance ref, `get_field("Skin Instance")` falling back to `"Skin"` when
/// the first is missing or negative.
pub(crate) fn skin_ref_negative_fallback(shape: &NifBlock) -> Option<i64> {
    let first = ref_id(shape.get_field("Skin Instance")).filter(|r| *r >= 0);
    first.or_else(|| ref_id(shape.get_field("Skin")).filter(|r| *r >= 0))
}

/// `get_field("Skin Instance") or get_field("Skin")` (Python truthiness: a zero ref falls through);
/// `None` when absent or negative.
pub(crate) fn skin_ref_truthy_or(shape: &NifBlock) -> Option<i64> {
    let first = shape.get_field("Skin Instance");
    let chosen = if truthy(first) { first } else { shape.get_field("Skin") };
    ref_id(chosen).filter(|r| *r >= 0)
}
