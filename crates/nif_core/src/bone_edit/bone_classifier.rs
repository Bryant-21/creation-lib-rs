use std::collections::{BTreeSet, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoneCategory {
    /// Rotation only, length locked.
    LimbSegment,
    /// Translate gizmo is the IK target.
    IkTip,
    /// Translate gizmo is the swivel control.
    IkPole,
    /// Translate gizmo is a direct local translation.
    Mount,
}

impl BoneCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LimbSegment => "limb_segment",
            Self::IkTip => "ik_tip",
            Self::IkPole => "ik_pole",
            Self::Mount => "mount",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct IkChain {
    pub root: String,
    pub mid: String,
    pub tip: String,
    pub pole_offset: [f64; 3],
}

use BoneCategory::{IkPole, IkTip, LimbSegment, Mount};

/// First match wins.
const DEFAULT_RULES: &[(&str, BoneCategory)] = &[
    ("*_skin", LimbSegment),
    ("AnimObject*", LimbSegment),
    ("*_Hand", IkTip),
    ("*_Foot", IkTip),
    ("*_ForeArm1", IkPole),
    ("*_Calf", IkPole),
    ("*_ForeArm2", LimbSegment),
    ("*_ForeArm3", LimbSegment),
    ("*_UpperArm", LimbSegment),
    ("*_Thigh", LimbSegment),
    ("*Collarbone", LimbSegment),
    ("Spine*", LimbSegment),
    ("Chest", LimbSegment),
    ("Neck", LimbSegment),
    ("HEAD", LimbSegment),
    ("Head", LimbSegment),
    ("head", LimbSegment),
    ("*Head", LimbSegment),
    ("Head*", LimbSegment),
    ("*_Foot_Toe", Mount),
    ("*_Toe*", Mount),
    ("*_Finger*", Mount),
    ("*_Thumb*", Mount),
    ("Pelvis*", Mount),
    ("COM*", Mount),
    ("Root", Mount),
    ("Camera*", Mount),
    ("Weapon*", Mount),
];

const HIDDEN_PATTERNS: [&str; 2] = ["*_skin", "AnimObject*"];

/// Case-sensitive glob with `*` and `?` (all the rule table needs; no `[...]` classes).
fn fnmatch_case(pattern: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut pi, mut ni, mut star, mut mark) = (0, 0, None, 0);
    while ni < n.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

#[derive(Debug, Default)]
pub struct BoneClassifier {
    overrides: HashMap<String, BoneCategory>,
}

impl BoneClassifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_override(&mut self, bone_name: &str, category: BoneCategory) {
        self.overrides.insert(bone_name.to_string(), category);
    }

    pub fn clear_override(&mut self, bone_name: &str) {
        self.overrides.remove(bone_name);
    }

    pub fn classify_one(&self, bone_name: &str) -> BoneCategory {
        if let Some(c) = self.overrides.get(bone_name) {
            return *c;
        }
        DEFAULT_RULES
            .iter()
            .find(|(pattern, _)| fnmatch_case(pattern, bone_name))
            .map_or(LimbSegment, |(_, c)| *c)
    }

    /// Category per bone; when `chains` is given, IK tips without a chain become mounts.
    pub fn classify_all(
        &self,
        bone_names: &[String],
        chains: Option<&HashMap<String, IkChain>>,
    ) -> Vec<(String, BoneCategory)> {
        bone_names
            .iter()
            .map(|name| {
                let mut cat = self.classify_one(name);
                if cat == IkTip && chains.is_some_and(|c| !c.contains_key(name)) {
                    cat = Mount;
                }
                (name.clone(), cat)
            })
            .collect()
    }

    /// Bones that never appear in the editor (NIF skin markers etc.).
    pub fn hidden_bones(&self, bone_names: &[String]) -> BTreeSet<String> {
        bone_names
            .iter()
            .filter(|n| HIDDEN_PATTERNS.iter().any(|p| fnmatch_case(p, n)))
            .cloned()
            .collect()
    }

    /// For every IK tip, walk parents to a `(root, mid, tip)` chain; tips without one are omitted.
    pub fn detect_chains(&self, bone_names: &[String], parent_indices: &[i32]) -> HashMap<String, IkChain> {
        let mut chains = HashMap::new();
        for (tip_idx, tip_name) in bone_names.iter().enumerate() {
            if self.classify_one(tip_name) != IkTip {
                continue;
            }
            let Some(mid_idx) = walk(tip_idx, bone_names, parent_indices, |n| self.classify_one(n) == IkPole)
            else {
                continue;
            };
            let Some(root_idx) =
                walk(mid_idx, bone_names, parent_indices, |n| n.ends_with("_UpperArm") || n.ends_with("_Thigh"))
            else {
                continue;
            };
            chains.insert(
                tip_name.clone(),
                IkChain {
                    root: bone_names[root_idx].clone(),
                    mid: bone_names[mid_idx].clone(),
                    tip: tip_name.clone(),
                    pole_offset: [0.0, 0.0, 1.0],
                },
            );
        }
        chains
    }
}

/// Walk up to ten ancestors of `start_idx`, returning the first one `accept` takes.
fn walk(start_idx: usize, bone_names: &[String], parent_indices: &[i32], accept: impl Fn(&str) -> bool) -> Option<usize> {
    let mut cur = parent_indices[start_idx];
    for _ in 0..10 {
        if cur < 0 || cur as usize >= bone_names.len() {
            return None;
        }
        if accept(&bone_names[cur as usize]) {
            return Some(cur as usize);
        }
        cur = parent_indices[cur as usize];
    }
    None
}
