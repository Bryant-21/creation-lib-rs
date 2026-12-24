use indexmap::IndexMap;

use super::quat_util::IDENTITY;
use super::{Quat, Vec3};
use havok_native::animation::bone_edit::PoseEdits;

const EPSILON: f64 = 1e-6;

/// `new_local_rot = rotations[bone] * existing`, `new_local_pos = existing + translations[bone]`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PoseDelta {
    pub rotations: IndexMap<String, Quat>,
    pub translations: IndexMap<String, Vec3>,
}

impl PoseDelta {
    pub fn is_empty(&self) -> bool {
        self.rotations.is_empty() && self.translations.is_empty()
    }

    pub fn edited_bones(&self) -> std::collections::BTreeSet<&str> {
        self.rotations.keys().chain(self.translations.keys()).map(String::as_str).collect()
    }

    /// Store a rotation delta; an effectively-identity quaternion removes the entry.
    pub fn set_rotation(&mut self, bone: &str, q: Quat) {
        if q[0].abs() < EPSILON && q[1].abs() < EPSILON && q[2].abs() < EPSILON && (q[3].abs() - 1.0).abs() < EPSILON {
            self.rotations.shift_remove(bone);
            return;
        }
        self.rotations.insert(bone.to_string(), q);
    }

    /// Store a translation delta; an effectively-zero vector removes the entry.
    pub fn set_translation(&mut self, bone: &str, v: Vec3) {
        if v.iter().all(|c| c.abs() < EPSILON) {
            self.translations.shift_remove(bone);
            return;
        }
        self.translations.insert(bone.to_string(), v);
    }

    pub fn clear_bone(&mut self, bone: &str) {
        self.rotations.shift_remove(bone);
        self.translations.shift_remove(bone);
    }

    /// `(rotation, translation)` with identity/zero filled in; `None` if the bone has no edits.
    pub fn get_local_transform(&self, bone: &str) -> Option<(Quat, Vec3)> {
        if !self.rotations.contains_key(bone) && !self.translations.contains_key(bone) {
            return None;
        }
        Some((
            self.rotations.get(bone).copied().unwrap_or(IDENTITY),
            self.translations.get(bone).copied().unwrap_or([0.0; 3]),
        ))
    }

    /// Value equality (numpy `allclose` with rtol 1e-5) used to drop no-op drags.
    pub fn equals(&self, other: &PoseDelta, atol: f64) -> bool {
        fn close(a: &[f64], b: &[f64], atol: f64) -> bool {
            a.iter().zip(b).all(|(x, y)| (x - y).abs() <= atol + 1e-5 * y.abs())
        }
        self.rotations.len() == other.rotations.len()
            && self.translations.len() == other.translations.len()
            && self.rotations.iter().all(|(k, v)| other.rotations.get(k).is_some_and(|o| close(v, o, atol)))
            && self.translations.iter().all(|(k, v)| other.translations.get(k).is_some_and(|o| close(v, o, atol)))
    }

    pub fn to_json(&self) -> serde_json::Value {
        let map = |m: serde_json::Map<String, serde_json::Value>| serde_json::Value::Object(m);
        serde_json::json!({
            "rotations": map(self.rotations.iter().map(|(k, v)| (k.clone(), serde_json::json!(v))).collect()),
            "translations": map(self.translations.iter().map(|(k, v)| (k.clone(), serde_json::json!(v))).collect()),
        })
    }
    pub fn from_json(data: &serde_json::Value) -> Result<Self, serde_json::Error> {
        use serde::de::Error;
        fn section<const N: usize>(
            data: &serde_json::Value,
            name: &str,
        ) -> Result<IndexMap<String, [f64; N]>, serde_json::Error> {
            let mut out = IndexMap::new();
            if let Some(obj) = data.get(name).and_then(|v| v.as_object()) {
                for (k, v) in obj {
                    let items: Vec<f64> = serde_json::from_value(v.clone())?;
                    let fixed = <[f64; N]>::try_from(items)
                        .map_err(|v| serde_json::Error::custom(format!("{name}.{k}: expected {N} numbers, got {}", v.len())))?;
                    out.insert(k.clone(), fixed);
                }
            }
            Ok(out)
        }
        Ok(Self { rotations: section(data, "rotations")?, translations: section(data, "translations")? })
    }
}

/// Havok applies edits by bone name and reports `bones_modified` in sorted order, so edits are
/// emitted sorted by name rather than in drag order.
impl From<&PoseDelta> for PoseEdits {
    fn from(delta: &PoseDelta) -> Self {
        let mut rotations: Vec<_> = delta.rotations.iter().map(|(b, q)| (b.clone(), *q)).collect();
        let mut translations: Vec<_> = delta.translations.iter().map(|(b, v)| (b.clone(), *v)).collect();
        rotations.sort_by(|a, b| a.0.cmp(&b.0));
        translations.sort_by(|a, b| a.0.cmp(&b.0));
        Self { rotations, translations }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bone_edit_pose_delta_converts_to_havok_pose_edits_sorted() {
        let mut delta = PoseDelta::default();
        delta.set_rotation("Spine", [0.0, 0.0, 0.5, 0.5]);
        delta.set_rotation("Arm", [1.0, 0.0, 0.0, 0.0]);
        delta.set_translation("Spine", [0.0, 2.0, 0.0]);
        delta.set_translation("Head", [0.1, 0.0, 0.0]);

        let edits = PoseEdits::from(&delta);

        assert_eq!(
            edits.rotations,
            vec![("Arm".to_string(), [1.0, 0.0, 0.0, 0.0]), ("Spine".to_string(), [0.0, 0.0, 0.5, 0.5])]
        );
        assert_eq!(
            edits.translations,
            vec![("Head".to_string(), [0.1, 0.0, 0.0]), ("Spine".to_string(), [0.0, 2.0, 0.0])]
        );
        assert_eq!(edits.edited_bones(), ["Arm", "Head", "Spine"]);
    }

}
