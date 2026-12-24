//! Replays `$MK_PARITY_DIR/c7/anim_text_data.json`: AnimTextData generated from the FO76
//! plugin must match the recorded baseline file for file (sha256). The generator repairs graphs in
//! place, so it runs on a scratch copy of the pristine `c7/anim_src` fixture.

use ck_native::anim_text_data::emit::generate_anim_text_data_from_plugin;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Skips (not fails) when the live plugin differs from the one the golden was generated from,
/// since a regen can rewrite it mid-test. The sidecar `c7/anim_text_plugin.json` records size and sha256.
fn plugin_matches_sidecar(dir: &Path, plugin: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join("anim_text_plugin.json")) else {
        return false;
    };
    let recorded: Value = serde_json::from_str(&text).unwrap();
    let Ok(meta) = std::fs::metadata(plugin) else {
        return false;
    };
    let mut hasher = Sha256::new();
    std::io::copy(&mut std::fs::File::open(plugin).unwrap(), &mut hasher).unwrap();
    meta.len() == recorded["size"].as_u64().unwrap()
        && format!("{:x}", hasher.finalize()) == recorded["sha256"].as_str().unwrap()
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn hash_tree(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            hash_tree(root, &path, out);
        } else {
            let rel = path.strip_prefix(root).unwrap().to_string_lossy().replace(char::from(92), "/");
            out.insert(rel, format!("{:x}", Sha256::digest(std::fs::read(&path).unwrap())));
        }
    }
}

#[test]
fn fo76_anim_text_data_matches_baseline() {
    let Some(dir) = std::env::var_os("MK_PARITY_DIR") else {
        eprintln!("MK_PARITY_DIR not set; skipping");
        return;
    };
    let dir = PathBuf::from(dir).join("c7");
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("anim_text_data.json")).unwrap()).unwrap();
    let plugin = Path::new(golden["plugin"].as_str().unwrap());
    if !plugin_matches_sidecar(&dir, plugin) {
        eprintln!("SKIP: {} differs from c7/anim_text_plugin.json (regenerated?); not comparing", plugin.display());
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let src = work.path().join("Meshes");
    let out = work.path().join("out");
    copy_tree(&dir.join("anim_src"), &src);
    std::fs::create_dir_all(&out).unwrap();

    let written = generate_anim_text_data_from_plugin(
        plugin,
        golden["game"].as_str().unwrap(),
        &src,
        &out,
        golden["base_meshes_root"].as_str().map(Path::new),
        &[],
        golden["mod_prefix"].as_str(),
        Some(4),
        &mut |_| {},
    )
    .unwrap();

    let mut actual = BTreeMap::new();
    hash_tree(&out, &out, &mut actual);
    let expected: BTreeMap<String, String> = golden["files"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
        .collect();
    let missing: Vec<_> = expected.keys().filter(|k| !actual.contains_key(*k)).take(10).collect();
    let extra: Vec<_> = actual.keys().filter(|k| !expected.contains_key(*k)).take(10).collect();
    let differing: Vec<_> = expected.iter().filter(|(k, v)| actual.get(*k).is_some_and(|a| a != *v)).map(|(k, _)| k).take(10).collect();
    assert!(missing.is_empty() && extra.is_empty() && differing.is_empty(), "missing {missing:?} extra {extra:?} differing {differing:?}");
    assert_eq!(u64::from(written), golden["written"].as_u64().unwrap());
    assert!(!actual.is_empty());
}
