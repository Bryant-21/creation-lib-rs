//! Per-record asset path extraction for native plugin indices.

use super::*;
use smol_str::SmolStr;

const ASSET_PATH_EXTENSIONS: &[&str] = &[
    ".nif", ".egt", ".dds", ".bgsm", ".bgem", ".mat", ".kf", ".hkx", ".hkt", ".wav", ".xwm", ".fuz",
];

pub(crate) fn extract_asset_paths(record: &ParsedRecord) -> Vec<AssetPathEntry> {
    let subrecords = effective_subrecords_for_record(record);
    extract_asset_paths_from_subrecords(record.signature.as_str(), &subrecords)
}

pub(crate) fn extract_asset_paths_from_subrecords(
    record_sig: &str,
    subrecords: &[ParsedSubrecord],
) -> Vec<AssetPathEntry> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for subrecord in subrecords {
        let sub_sig = subrecord.signature.as_str();
        let Some(default_kind) = asset_kind_for_subrecord(record_sig, sub_sig) else {
            continue;
        };
        let Some(path) = subrecord_as_path(subrecord) else {
            continue;
        };
        if record_sig == "IDLE" && sub_sig == "MODL" && !has_known_asset_extension(path.as_str()) {
            continue;
        }
        // Skyrim-and-later ARMO MODL is the ARMA FormID after INDX; its four bytes can decode as a
        // short "path" (`5_/`, `Z/%`). FO3/FNV ARMO MODL is a real model path, never four bytes.
        if record_sig == "ARMO" && sub_sig == "MODL" && subrecord.data.len() == 4 {
            continue;
        }
        let path = if record_sig == "MSWP" {
            match material_swap_file(path) {
                Some(path) => path,
                None => continue,
            }
        } else {
            path
        };
        let kind = asset_kind_for_path(default_kind, path.as_str());
        let path = normalize_asset_path(kind.as_str(), path);
        let model_role =
            if record_sig == "ARMA" && matches!(sub_sig, "MOD2" | "MOD3" | "MOD4" | "MOD5") {
                sub_sig
            } else {
                ""
            };
        let dedup_key = (kind.clone(), path.to_ascii_lowercase(), model_role);
        if !seen.insert(dedup_key) {
            continue;
        }
        out.push(AssetPathEntry {
            kind,
            path,
            source_subrecord_sig: SmolStr::new(sub_sig),
        });
    }
    out
}

pub(crate) fn asset_kind_for_subrecord(record_sig: &str, sub_sig: &str) -> Option<SmolStr> {
    match (record_sig, sub_sig) {
        (_, "MODL" | "MOD2" | "MOD3" | "MOD4" | "MOD5") => Some(SmolStr::new("nif")),
        // FO4-layout AMMO (FO4, FO76, Starfield): NAM1 is the shell casing model.
        ("AMMO", "NAM1") => Some(SmolStr::new("nif")),
        (_, "ICON" | "MICO") => Some(SmolStr::new("texture")),
        ("TXST", "TX00" | "TX01" | "TX02" | "TX03" | "TX04" | "TX05" | "TX06" | "TX07") => {
            Some(SmolStr::new("texture"))
        }
        // Weather cloud layers: FO3/FNV name the first four, every later game
        // numbers all thirty-two `<n>0TX`.  Record-scoped so it cannot capture
        // RACE/IDLE ANAM-BNAM behaviors or MSWP BNAM materials.
        ("WTHR", "DNAM" | "CNAM" | "ANAM" | "BNAM") => Some(SmolStr::new("texture")),
        ("WTHR", sub) if sub.len() == 4 && sub.ends_with("0TX") => Some(SmolStr::new("texture")),
        // Climate sun and sun glare: left out, the sun quad draws FO4's purple missing-texture square.
        ("CLMT", "FNAM" | "GNAM") => Some(SmolStr::new("texture")),
        // Particle, holes, membrane palette and particle palette textures (the fill texture is ICON).
        ("EFSH", "ICO2" | "NAM7" | "NAM8" | "NAM9") => Some(SmolStr::new("texture")),
        // Water noise layers (FO3/FNV: the one noise map).
        ("WATR", "NAM2" | "NAM3" | "NAM4" | "NNAM") => Some(SmolStr::new("texture")),
        // The rock texture distant terrain blends in up close.
        ("WRLD", "TNAM" | "UNAM") => Some(SmolStr::new("texture")),
        // What the water in the cell reflects.
        ("CELL", "XWEM") => Some(SmolStr::new("texture")),
        // BNAM is the swapped-out material, SNAM the one swapped in (often referenced nowhere else).
        ("MSWP", "BNAM" | "SNAM" | "MNAM") => Some(SmolStr::new("material")),
        ("IDLE", "BNAM") => Some(SmolStr::new("behavior")),
        ("RACE", "ANAM") => Some(SmolStr::new("behavior")),
        ("SNDR", "ANAM" | "FNAM") => Some(SmolStr::new("sound")),
        ("SOUN", "FNAM") => Some(SmolStr::new("sound")),
        ("MUSC" | "MUST", "ANAM" | "FNAM") => Some(SmolStr::new("sound")),
        _ => None,
    }
}

fn asset_kind_for_path(default_kind: SmolStr, path: &str) -> SmolStr {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".kf") {
        return SmolStr::new("kf_animation");
    }
    if lower.ends_with(".hkx") || lower.ends_with(".hkt") {
        return SmolStr::new("behavior");
    }
    if lower.ends_with(".nif") {
        return SmolStr::new("nif");
    }
    default_kind
}

pub(crate) fn subrecord_as_path(subrecord: &ParsedSubrecord) -> Option<String> {
    let bytes = subrecord.data.as_ref();
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let value = std::str::from_utf8(&bytes[..end]).ok()?.trim();
    if value.is_empty() || !looks_like_asset_path(value) {
        return None;
    }
    Some(value.replace('\\', "/"))
}

/// The material file a swap path names: wildcard patterns name none, and FO76 may leave off `.bgsm`.
fn material_swap_file(path: String) -> Option<String> {
    if path.contains('*') {
        return None;
    }
    let name = path.rsplit('/').next().unwrap_or_default();
    Some(if name.contains('.') { path } else { format!("{path}.bgsm") })
}

fn has_known_asset_extension(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    ASSET_PATH_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

fn looks_like_asset_path(value: &str) -> bool {
    if value.chars().any(char::is_control) {
        return false;
    }
    if value.contains('\\') || value.contains('/') {
        return true;
    }
    has_known_asset_extension(value)
}

fn normalize_asset_path(kind: &str, path: String) -> String {
    if kind == "sound" && path.to_ascii_lowercase().starts_with("data/") {
        path[5..].to_string()
    } else {
        path
    }
}

#[cfg(test)]
mod tests {
    use super::ParsedSubrecord;
    use super::{asset_kind_for_subrecord, extract_asset_paths_from_subrecords};
    use bytes::Bytes;
    use smol_str::SmolStr;

    fn path_subrecord(signature: &str, path: &str) -> ParsedSubrecord {
        let mut data = path.as_bytes().to_vec();
        data.push(0);
        ParsedSubrecord {
            signature: SmolStr::new(signature),
            data: Bytes::from(data),
            semantic_type: None,
        }
    }

    #[test]
    fn weather_cloud_layer_names_stay_scoped_to_weather_records() {
        // The same 4CCs mean behavior or material elsewhere.
        assert_eq!(
            asset_kind_for_subrecord("RACE", "ANAM").as_deref(),
            Some("behavior")
        );
        assert_eq!(
            asset_kind_for_subrecord("IDLE", "BNAM").as_deref(),
            Some("behavior")
        );
        assert_eq!(
            asset_kind_for_subrecord("MSWP", "BNAM").as_deref(),
            Some("material")
        );
        assert_eq!(
            asset_kind_for_subrecord("MSWP", "SNAM").as_deref(),
            Some("material")
        );
        assert_eq!(asset_kind_for_subrecord("STAT", "DNAM"), None);
        assert_eq!(asset_kind_for_subrecord("STAT", "00TX"), None);
    }

    #[test]
    fn effect_shader_water_and_distant_terrain_textures_are_indexed() {
        for (record, field) in [("EFSH", "NAM7"), ("EFSH", "NAM8"), ("EFSH", "NAM9"), ("EFSH", "ICO2"), ("WATR", "NAM2"), ("WATR", "NNAM"), ("WRLD", "TNAM"), ("CELL", "XWEM")] {
            let assets = extract_asset_paths_from_subrecords(record, &[path_subrecord(field, "Effects\\Gradients\\GradRedEnch.dds")]);
            assert_eq!(assets.iter().map(|asset| asset.kind.as_str()).collect::<Vec<_>>(), ["texture"], "{record} {field}");
        }
    }

    #[test]
    fn fnv_idle_modl_indexes_human_kf_as_animation() {
        let assets = extract_asset_paths_from_subrecords(
            "IDLE",
            &[path_subrecord(
                "MODL",
                "Characters\\_Male\\IdleAnims\\dlcpittweldinghighidle.kf",
            )],
        );

        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].kind.as_str(), "kf_animation");
        assert_eq!(
            assets[0].path,
            "Characters/_Male/IdleAnims/dlcpittweldinghighidle.kf"
        );
        assert_eq!(assets[0].source_subrecord_sig.as_str(), "MODL");
    }

    #[test]
    fn fnv_idle_modl_directory_is_topology_not_an_asset() {
        let assets = extract_asset_paths_from_subrecords(
            "IDLE",
            &[path_subrecord("MODL", "creatures\\NVGecko\\IdleAnims")],
        );

        assert!(assets.is_empty());
    }

    #[test]
    fn armo_modl_form_id_is_not_a_model_path() {
        // Starfield ARMO 01D1DE: ARMA ids whose bytes read as `5_/`.
        let form_id = ParsedSubrecord {
            signature: SmolStr::new("MODL"),
            data: Bytes::from_static(&[0x35, 0x5F, 0x2F, 0x00]),
            semantic_type: None,
        };
        assert!(extract_asset_paths_from_subrecords("ARMO", &[form_id]).is_empty());

        let fnv_biped = path_subrecord("MODL", "armor\\leather\\m\\outfit.nif");
        let assets = extract_asset_paths_from_subrecords("ARMO", &[fnv_biped]);
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].path, "armor/leather/m/outfit.nif");
    }

    #[test]
    fn material_swaps_collect_files_not_wildcards() {
        let subrecords = [
            path_subrecord("BNAM", "BackPacks\\Backpack_01\\Backpack_01_*"),
            path_subrecord("SNAM", "BackPacks\\Backpack_01\\Backpack_01_Military"),
            path_subrecord("BNAM", "landscape\\ground\\craterdebris01*.bgsm"),
            path_subrecord("SNAM", "setdressing\\backpack\\backpack.bgsm"),
        ];
        let paths: Vec<_> =
            extract_asset_paths_from_subrecords("MSWP", &subrecords).into_iter().map(|a| a.path).collect();
        assert_eq!(paths, ["BackPacks/Backpack_01/Backpack_01_Military.bgsm", "setdressing/backpack/backpack.bgsm"]);
    }
}
