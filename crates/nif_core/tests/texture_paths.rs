//! Recorded `_normalize_texture_path` cases (`nif_core/texture_paths/`) and the save path.
use std::path::PathBuf;

use nif_core_native::model::{NifFile, NifValue};
use nif_core_native::texture_paths::normalize_texture_path;

fn parity_missing() -> bool {
    let missing = std::env::var_os("MK_PARITY_DIR").is_none_or(|dir| !std::path::Path::new(&dir).exists());
    if missing {
        eprintln!("skipped {}: MK_PARITY_DIR is not set", module_path!());
    }
    missing
}

fn parity() -> PathBuf {
    PathBuf::from(std::env::var("MK_PARITY_DIR").unwrap_or_default())
}

#[test]
fn normalize_texture_path_matches_baseline() {
    if parity_missing() { return; }
    let cases: serde_json::Value =
        serde_json::from_slice(&std::fs::read(parity().join("nif_core/texture_paths/normalize_texture_path.json")).unwrap()).unwrap();
    let cases = cases.as_array().unwrap();
    assert!(cases.len() > 20);
    for case in cases {
        let input = case["input"].as_str().unwrap();
        assert_eq!(normalize_texture_path(input), case["output"].as_str().unwrap(), "input {input:?}");
    }
}

#[test]
fn save_writes_data_relative_texture_paths() {
    if parity_missing() { return; }
    let fixture = parity().join("a1/3d/aligner/fixtures/10mmpistol.nif");
    let mut nif = NifFile::load(&fixture).unwrap();
    let mut edited = 0;
    for block in nif.blocks.iter_mut().filter(|b| b.type_name == "BSShaderTextureSet") {
        if let Some(NifValue::Array(textures)) = block.get_field_mut("Textures")
            && let Some(NifValue::String(first)) = textures.first_mut()
        {
            *first = r"C:\Mods\MyMod\Data\Textures\weapons\a_d.dds".into();
            edited += 1;
        }
    }
    assert!(edited > 0, "fixture has no BSShaderTextureSet");
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.nif");
    nif.save(Some(out.clone())).unwrap();
    let reloaded = NifFile::load(&out).unwrap();
    let texture = reloaded
        .blocks
        .iter()
        .filter(|b| b.type_name == "BSShaderTextureSet")
        .find_map(|b| match b.get_field("Textures") {
            Some(NifValue::Array(t)) => match t.first() {
                Some(NifValue::String(s)) if s.ends_with("a_d.dds") => Some(s.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("edited texture survives");
    assert_eq!(texture, r"Textures\weapons\a_d.dds");
}
