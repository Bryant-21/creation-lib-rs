use crate::game_profiles::GameProfile;

// Roles missing in the target game map to a sibling role. "lighting" -> "glow" (not "specular")
// keeps two BGSM slots from pointing at the same _s.dds.
const ROLE_FALLBACKS: &[(&str, &str)] = &[
    ("lighting", "glow"),
    ("reflectivity", "specular"),
    ("roughness", "specular"),
    ("metallic", "specular"),
    ("specular", "reflectivity"),
];

/// Stem and extension of the last path component, matching Python's PurePosixPath.stem/suffix.
fn stem_and_suffix(filename: &str) -> (&str, &str) {
    let name = filename.rsplit('/').next().unwrap_or(filename);
    match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    }
}

pub fn detect_texture_role(filename: &str, profile: &GameProfile) -> Option<&'static str> {
    let (stem, _) = stem_and_suffix(filename);
    let stem = stem.to_ascii_lowercase();
    let mut suffixes = profile.texture_suffixes.to_vec();
    // Longest suffix first so "_normal" wins over "_n"; stable sort keeps table order on ties.
    suffixes.sort_by_key(|(_, suffix)| std::cmp::Reverse(suffix.len()));
    suffixes
        .into_iter()
        .find(|(_, suffix)| stem.ends_with(&suffix.to_ascii_lowercase()))
        .map(|(role, _)| role)
}

fn suffix_for(profile: &GameProfile, role: &str) -> Option<&'static str> {
    profile.texture_suffixes.iter().find(|(r, _)| *r == role).map(|(_, s)| *s)
}

fn target_suffix(profile: &GameProfile, role: &str) -> Option<&'static str> {
    suffix_for(profile, role).or_else(|| {
        let (_, fallback) = ROLE_FALLBACKS.iter().find(|(r, _)| *r == role)?;
        suffix_for(profile, fallback)
    })
}

/// The directory part is dropped when a suffix is replaced.
pub fn convert_texture_name(filename: &str, source: &GameProfile, target: &GameProfile) -> String {
    let Some(role) = detect_texture_role(filename, source) else {
        return filename.to_string();
    };
    let (Some(source_suffix), Some(target_suffix)) = (suffix_for(source, role), target_suffix(target, role)) else {
        return filename.to_string();
    };
    let (stem, ext) = stem_and_suffix(filename);
    // ASCII lowercasing keeps byte offsets aligned with `stem`.
    let Some(idx) = stem.to_ascii_lowercase().rfind(&source_suffix.to_ascii_lowercase()) else {
        return filename.to_string();
    };
    format!("{}{}{}", &stem[..idx], target_suffix, ext)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_profiles::{FO4, FO76, STARFIELD};

    #[test]
    fn convert_cases_match_python_baseline() {
        let cases = [
            ("armor_r.dds", &FO76, &FO4, "armor_s.dds"),
            ("armor_l.dds", &FO76, &FO4, "armor_g.dds"),
            ("armor_s.dds", &FO4, &FO76, "armor_r.dds"),
            ("armor_d.dds", &FO4, &FO76, "armor_d.dds"),
            ("armor_n.dds", &FO4, &FO76, "armor_n.dds"),
            ("gun_color.dds", &STARFIELD, &FO4, "gun_d.dds"),
            ("gun_normal.dds", &STARFIELD, &FO4, "gun_n.dds"),
            ("custom_texture.dds", &FO4, &FO76, "custom_texture.dds"),
        ];
        for (name, src, dst, expected) in cases {
            assert_eq!(convert_texture_name(name, src, dst), expected, "{name}");
        }
    }

    // MK_PARITY_DIR = data/parity; c6/ holds the recorded goldens.
    #[test]
    fn matches_python_baseline_goldens() {
        let Some(dir) = std::env::var_os("MK_PARITY_DIR") else { return };
        let text = source_vfs::read_to_string(std::path::Path::new(&dir).join("c6").join("naming.json")).unwrap();
        let golden: serde_json::Value = serde_json::from_str(&text).unwrap();
        let profile = |id: &str| crate::game_profiles::get_profile(id).unwrap_or_else(|| panic!("profile {id}"));
        let mut mismatches = Vec::new();
        for row in golden["detect"].as_array().unwrap() {
            let name = row["filename"].as_str().unwrap();
            let got = detect_texture_role(name, profile(row["profile"].as_str().unwrap()));
            if got != row["role"].as_str() {
                mismatches.push(format!("detect {row}: got {got:?}"));
            }
        }
        for row in golden["convert"].as_array().unwrap() {
            let name = row["filename"].as_str().unwrap();
            let src = profile(row["src"].as_str().unwrap());
            let dst = profile(row["dst"].as_str().unwrap());
            let got = convert_texture_name(name, src, dst);
            if Some(got.as_str()) != row["expected"].as_str() {
                mismatches.push(format!("convert {row}: got {got:?}"));
            }
        }
        assert!(mismatches.is_empty(), "{} mismatches, first: {:?}", mismatches.len(), &mismatches[..mismatches.len().min(5)]);
    }
}
