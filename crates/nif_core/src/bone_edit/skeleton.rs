use std::collections::HashMap;

use regex::Regex;

use super::quat_util::{mat_mul, mat_vec, quat_to_matrix};
use super::{Mat3, Quat, Vec3};
use crate::model::{NifFile, NifValue};

#[derive(Debug, Clone)]
pub struct SkeletonManager {
    pub bone_names: Vec<String>,
    pub parent_indices: Vec<i32>,
    pub ref_translations: Vec<Vec3>,
    pub ref_rotations: Vec<Quat>,
    pub ref_scales: Vec<Vec3>,
    name_to_idx: HashMap<String, usize>,
    children: HashMap<usize, Vec<usize>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoneTransform {
    pub translation: Vec3,
    pub rotation: Quat,
}

fn floats(group: &str) -> Result<Vec<f64>, String> {
    group.split_whitespace().map(|x| x.parse::<f64>().map_err(|e| format!("bad float {x:?}: {e}"))).collect()
}

fn param<'a, 'b>(obj: roxmltree::Node<'a, 'b>, name: &str) -> Option<roxmltree::Node<'a, 'b>> {
    obj.children().find(|c| c.has_tag_name("hkparam") && c.attribute("name") == Some(name))
}

impl SkeletonManager {
    pub fn new(
        bone_names: Vec<String>,
        parent_indices: Vec<i32>,
        ref_translations: Vec<Vec3>,
        ref_rotations: Vec<Quat>,
        ref_scales: Vec<Vec3>,
    ) -> Self {
        let name_to_idx = bone_names.iter().enumerate().map(|(i, n)| (n.clone(), i)).collect();
        let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
        for (i, p) in parent_indices.iter().enumerate() {
            if *p >= 0 {
                children.entry(*p as usize).or_default().push(i);
            }
        }
        Self { bone_names, parent_indices, ref_translations, ref_rotations, ref_scales, name_to_idx, children }
    }

    pub fn bone_count(&self) -> usize {
        self.bone_names.len()
    }

    pub fn bone_names(&self) -> Vec<String> {
        self.bone_names.clone()
    }

    pub fn from_hkx_bytes(data: &[u8]) -> Result<Self, String> {
        let xml = havok_native::api::havok_hkx_to_xml(data).map_err(|e| e.to_string())?;
        Self::from_xml(&xml)
    }

    /// Parse the first `hkaSkeleton` from unpacked TagXML.
    pub fn from_xml(xml: &str) -> Result<Self, String> {
        let doc = roxmltree::Document::parse_with_options(
            xml,
            roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() },
        )
        .map_err(|e| e.to_string())?;
        let obj = doc
            .descendants()
            .find(|n| n.has_tag_name("hkobject") && n.attribute("class") == Some("hkaSkeleton"))
            .ok_or("No hkaSkeleton found")?;

        let mut bone_names = Vec::new();
        if let Some(bones) = param(obj, "bones") {
            for bone in bones.children().filter(|c| c.has_tag_name("hkobject")) {
                let name = param(bone, "name").and_then(|p| p.text()).map(str::trim).filter(|t| !t.is_empty());
                if let Some(name) = name {
                    bone_names.push(name.to_string());
                }
            }
        }

        let parent_indices: Vec<i32> = param(obj, "parentIndices")
            .and_then(|p| p.text())
            .map(|t| {
                t.split_whitespace()
                    .filter(|x| {
                        let digits = x.trim_start_matches('-');
                        !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
                    })
                    .filter_map(|x| x.parse().ok())
                    .collect()
            })
            .unwrap_or_default();

        let (mut trans, mut rots, mut scales) = (Vec::new(), Vec::new(), Vec::new());
        if let Some(text) = param(obj, "referencePose").and_then(|p| p.text()) {
            let paren = Regex::new(r"\(([^)]+)\)").expect("static regex");
            let groups: Vec<&str> = paren.captures_iter(text).map(|c| c.get(1).expect("group").as_str()).collect();
            if groups.first().is_some_and(|g| g.split_whitespace().count() >= 12) {
                for g in &groups {
                    let v = floats(g)?;
                    if v.len() < 11 {
                        return Err("short compact referencePose group".into());
                    }
                    trans.push([v[0], v[1], v[2]]);
                    rots.push([v[4], v[5], v[6], v[7]]);
                    scales.push([v[8], v[9], v[10]]);
                }
            } else {
                for chunk in groups.chunks_exact(3) {
                    let (t, q, s) = (floats(chunk[0])?, floats(chunk[1])?, floats(chunk[2])?);
                    if t.len() < 3 || q.len() < 4 || s.len() < 3 {
                        return Err("short referencePose triplet".into());
                    }
                    trans.push([t[0], t[1], t[2]]);
                    rots.push([q[0], q[1], q[2], q[3]]);
                    scales.push([s[0], s[1], s[2]]);
                }
            }
        }
        Ok(Self::new(bone_names, parent_indices, trans, rots, scales))
    }

    pub fn get_bone_index(&self, name: &str) -> Option<usize> {
        self.name_to_idx.get(name).copied()
    }

    pub fn get_children(&self, name: &str) -> Vec<&str> {
        self.name_to_idx
            .get(name)
            .and_then(|i| self.children.get(i))
            .map(|c| c.iter().map(|ci| self.bone_names[*ci].as_str()).collect())
            .unwrap_or_default()
    }

    /// World translation and rotation matrix for every bone (FK walk; parents precede children).
    pub fn world_transforms(&self) -> Vec<(Vec3, Mat3)> {
        let n = self.bone_count();
        let mut out: Vec<(Vec3, Mat3)> = Vec::with_capacity(n);
        for i in 0..n {
            let local_t = self.ref_translations[i];
            let local_r = quat_to_matrix(self.ref_rotations[i]);
            let parent = self.parent_indices[i];
            if parent < 0 || parent as usize >= n {
                out.push((local_t, local_r));
                continue;
            }
            let (pt, pr) = out[parent as usize];
            let rt = mat_vec(&pr, local_t);
            let wr = mat_mul(&pr, &local_r);
            out.push(([rt[0] + pt[0], rt[1] + pt[1], rt[2] + pt[2]], wr));
        }
        out
    }

    pub fn get_bone_local_transform(&self, name: &str) -> Option<BoneTransform> {
        let i = self.get_bone_index(name)?;
        Some(BoneTransform { translation: self.ref_translations[i], rotation: self.ref_rotations[i] })
    }

    pub fn get_bone_world_transform(&self, name: &str) -> Option<(Vec3, Mat3)> {
        let i = self.get_bone_index(name)?;
        Some(self.world_transforms()[i])
    }

    /// Add NiNode bones from a NIF skeleton that the HKX lacks (the `_skin` marker bones used for mesh
    /// deformation), with their NIF local transforms. Returns the number of bones added.
    pub fn augment_from_nif(&mut self, nif: &NifFile) -> usize {
        use crate::skinning::nif_access::{mat_named, name_str, ref_id, xyz};

        struct NifBone {
            name: String,
            translation: Vec3,
            rotation: Mat3,
        }
        let mut bones: Vec<(usize, NifBone)> = Vec::new();
        let mut parent_map: HashMap<usize, usize> = HashMap::new();
        for (i, block) in nif.blocks.iter().enumerate() {
            if block.type_name != "NiNode" {
                continue;
            }
            let Some(name) = name_str(block).filter(|n| !n.is_empty()) else { continue };
            let rot = block.get_field("Rotation");
            let m = |a, b, d| mat_named(rot, a, b, d);
            bones.push((
                i,
                NifBone {
                    name: name.to_string(),
                    translation: xyz(block.get_field("Translation")),
                    rotation: [
                        [m(1, 1, 1.0), m(2, 1, 0.0), m(3, 1, 0.0)],
                        [m(1, 2, 0.0), m(2, 2, 1.0), m(3, 2, 0.0)],
                        [m(1, 3, 0.0), m(2, 3, 0.0), m(3, 3, 1.0)],
                    ],
                },
            ));
            if let Some(NifValue::Array(children)) = block.get_field("Children") {
                for child in children {
                    if let Some(c) = ref_id(Some(child)).filter(|c| *c >= 0) {
                        parent_map.insert(c as usize, i);
                    }
                }
            }
        }
        let named: HashMap<usize, &str> = bones.iter().map(|(i, b)| (*i, b.name.as_str())).collect();

        let mut added = 0;
        for (block_id, bone) in &bones {
            if self.name_to_idx.contains_key(&bone.name) {
                continue;
            }
            let parent_idx = parent_map
                .get(block_id)
                .and_then(|pid| named.get(pid))
                .and_then(|pname| self.name_to_idx.get(*pname))
                .map_or(-1, |i| *i as i32);
            let new_idx = self.bone_names.len();
            self.bone_names.push(bone.name.clone());
            self.parent_indices.push(parent_idx);
            self.ref_translations.push(bone.translation);
            self.ref_rotations.push(rotation_matrix_to_quat(&bone.rotation));
            self.ref_scales.push([1.0, 1.0, 1.0]);
            self.name_to_idx.insert(bone.name.clone(), new_idx);
            if parent_idx >= 0 {
                self.children.entry(parent_idx as usize).or_default().push(new_idx);
            }
            added += 1;
        }
        added
    }

    pub fn augment_from_nif_path(&mut self, path: &std::path::Path) -> Result<usize, String> {
        let nif = NifFile::load(path).map_err(|e| e.to_string())?;
        Ok(self.augment_from_nif(&nif))
    }
}

fn rotation_matrix_to_quat(m: &Mat3) -> Quat {
    let trace = m[0][0] + m[1][1] + m[2][2];
    let (x, y, z, w);
    if trace > 0.0 {
        let s = 0.5 / (trace + 1.0).sqrt();
        w = 0.25 / s;
        x = (m[2][1] - m[1][2]) * s;
        y = (m[0][2] - m[2][0]) * s;
        z = (m[1][0] - m[0][1]) * s;
    } else if m[0][0] > m[1][1] && m[0][0] > m[2][2] {
        let s = 2.0 * (1.0 + m[0][0] - m[1][1] - m[2][2]).sqrt();
        w = (m[2][1] - m[1][2]) / s;
        x = 0.25 * s;
        y = (m[0][1] + m[1][0]) / s;
        z = (m[0][2] + m[2][0]) / s;
    } else if m[1][1] > m[2][2] {
        let s = 2.0 * (1.0 + m[1][1] - m[0][0] - m[2][2]).sqrt();
        w = (m[0][2] - m[2][0]) / s;
        x = (m[0][1] + m[1][0]) / s;
        y = 0.25 * s;
        z = (m[1][2] + m[2][1]) / s;
    } else {
        let s = 2.0 * (1.0 + m[2][2] - m[0][0] - m[1][1]).sqrt();
        w = (m[1][0] - m[0][1]) / s;
        x = (m[0][2] + m[2][0]) / s;
        y = (m[1][2] + m[2][1]) / s;
        z = 0.25 * s;
    }
    [x, y, z, w]
}
