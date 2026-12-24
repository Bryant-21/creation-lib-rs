//! HKX animation editing for the bone editor. Takes plain data (`PoseEdits`, bone-name slices) rather
//! than nif_core's `PoseDelta` and `SkeletonManager`, because nif_core depends on this crate.

pub mod apply_pose;
pub mod pose_writer;
pub mod spline_patcher;

use crate::hkx::types::HkxValue;
use crate::hkx::{HkxFile, HkxObject};

pub type Quat = [f64; 4];
pub type Vec3 = [f64; 3];

/// Parent-local per-bone edits: `new_rot = delta * existing`, `new_pos = existing + delta`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PoseEdits {
    pub rotations: Vec<(String, Quat)>,
    pub translations: Vec<(String, Vec3)>,
}

impl PoseEdits {
    pub fn is_empty(&self) -> bool {
        self.rotations.is_empty() && self.translations.is_empty()
    }

    pub fn edited_bones(&self) -> Vec<&str> {
        let set: std::collections::BTreeSet<&str> = self
            .rotations
            .iter()
            .map(|(n, _)| n.as_str())
            .chain(self.translations.iter().map(|(n, _)| n.as_str()))
            .collect();
        set.into_iter().collect()
    }
}

pub(crate) fn quat_multiply(q1: Quat, q2: Quat) -> Quat {
    let [x1, y1, z1, w1] = q1;
    let [x2, y2, z2, w2] = q2;
    [
        w1 * x2 + x1 * w2 + y1 * z2 - z1 * y2,
        w1 * y2 - x1 * z2 + y1 * w2 + z1 * x2,
        w1 * z2 + x1 * y2 - y1 * x2 + z1 * w2,
        w1 * w2 - x1 * x2 - y1 * y2 - z1 * z2,
    ]
}

/// Identity for a zero-length input. Norm uses an FMA chain to match numpy's BLAS dot.
pub(crate) fn quat_normalize(q: Quat) -> Quat {
    let n = q[3].mul_add(q[3], q[2].mul_add(q[2], q[1].mul_add(q[1], q[0] * q[0]))).sqrt();
    if n < 1e-12 {
        return [0.0, 0.0, 0.0, 1.0];
    }
    [q[0] / n, q[1] / n, q[2] / n, q[3] / n]
}

pub(crate) fn find_object<'a>(file: &'a HkxFile, class_name: &str) -> Option<&'a HkxObject> {
    file.objects().iter().find(|o| o.class_name == class_name)
}

pub(crate) fn find_object_mut<'a>(file: &'a mut HkxFile, class_name: &str) -> Option<&'a mut HkxObject> {
    file.objects_mut().iter_mut().find(|o| o.class_name == class_name)
}

pub(crate) fn member<'a>(obj: &'a HkxObject, name: &str) -> Option<&'a HkxValue> {
    obj.members.iter().find(|m| m.name == name).map(|m| &m.value)
}

pub(crate) fn member_mut<'a>(obj: &'a mut HkxObject, name: &str) -> Option<&'a mut HkxValue> {
    obj.members.iter_mut().find(|m| m.name == name).map(|m| &mut m.value)
}

pub(crate) fn value_int(v: &HkxValue) -> Option<i128> {
    Some(match v {
        HkxValue::I8(x) => *x as i128,
        HkxValue::U8(x) => *x as i128,
        HkxValue::I16(x) => *x as i128,
        HkxValue::U16(x) => *x as i128,
        HkxValue::I32(x) => *x as i128,
        HkxValue::U32(x) => *x as i128,
        HkxValue::I64(x) => *x as i128,
        HkxValue::U64(x) => *x as i128,
        _ => return None,
    })
}

/// An integer of the same width and signedness as `template`.
pub(crate) fn int_like(template: &HkxValue, x: i128) -> HkxValue {
    match template {
        HkxValue::I8(_) => HkxValue::I8(x as i8),
        HkxValue::U8(_) => HkxValue::U8(x as u8),
        HkxValue::I16(_) => HkxValue::I16(x as i16),
        HkxValue::U16(_) => HkxValue::U16(x as u16),
        HkxValue::I32(_) => HkxValue::I32(x as i32),
        HkxValue::U32(_) => HkxValue::U32(x as u32),
        HkxValue::I64(_) => HkxValue::I64(x as i64),
        _ => HkxValue::U64(x as u64),
    }
}

pub(crate) fn direct_int(obj: &HkxObject, name: &str, default: i128) -> i128 {
    member(obj, name).and_then(value_int).unwrap_or(default)
}

pub(crate) fn set_direct_int(obj: &mut HkxObject, name: &str, x: i128) {
    if let Some(v) = member_mut(obj, name)
        && value_int(v).is_some()
    {
        *v = int_like(v, x);
    }
}

pub(crate) fn int_array(obj: &HkxObject, name: &str) -> Option<Vec<i128>> {
    match member(obj, name)? {
        HkxValue::Array(items) => items.iter().map(value_int).collect(),
        _ => None,
    }
}

/// Replace an int array's contents, keeping the element type of the old contents (or `default_tpl`).
pub(crate) fn set_int_array(obj: &mut HkxObject, name: &str, values: &[i128], default_tpl: &HkxValue) {
    if let Some(HkxValue::Array(items)) = member_mut(obj, name) {
        let tpl = items.first().cloned().unwrap_or_else(|| default_tpl.clone());
        *items = values.iter().map(|&x| int_like(&tpl, x)).collect();
    }
}

#[cfg(test)]
mod tests;
