#![cfg(feature = "game-data")]
//! Parity with `texture_upgrader.upgrade_mod` over the recorded goldens. Needs MK_PARITY_DIR; skips without it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bsarchive_native::archive_api::{archive_info, extract_archive_impl};
use material_upgrade_native::mod_upgrade::{UPGRADED_DIR, upgrade_mod};
use serde_json::Value;
use sha2::{Digest, Sha256};

fn sha256(path: &Path) -> String {
    format!("{:x}", Sha256::digest(std::fs::read(path).unwrap()))
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn files_under(root: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(root).into_iter().map(|e| e.unwrap()).filter(|e| e.file_type().is_file()).map(|e| e.into_path()).collect()
}

fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/")
}

fn archive_members(archive: &Path) -> BTreeMap<String, String> {
    let scratch = tempfile::tempdir().unwrap();
    extract_archive_impl(archive, scratch.path(), 1, None).unwrap();
    files_under(scratch.path()).iter().map(|p| (rel(scratch.path(), p).to_lowercase(), sha256(p))).collect()
}

fn run_case(parity: &Path, case: &str) {
    let texture = parity.join("u5/texture");
    let manifest: Value = serde_json::from_slice(&std::fs::read(texture.join("expected").join(case).join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["hash"], "sha256");
    let fixture = texture.join("fixture");
    let work = tempfile::tempdir().unwrap();
    let mod_name = manifest["fixture"].as_str().unwrap();
    let mod_dir = work.path().join(mod_name);
    copy_tree(&fixture.join(mod_name), &mod_dir);

    let cancel = manifest["cancel_requested"].as_bool().unwrap();
    let mut calls: Vec<String> = Vec::new();
    let output_root = if manifest["replace"].as_bool().unwrap() { mod_dir.clone() } else { mod_dir.join(UPGRADED_DIR) };
    let report = upgrade_mod(&mod_dir, &fixture.join("Data"), &output_root, Some(1), &mut |_, _, message| {
        calls.push(message.to_string());
        !cancel
    })
    .unwrap();

    let expected_root = manifest["output_root"].as_str().unwrap();
    let expected_root = if expected_root == "." { mod_dir.clone() } else { mod_dir.join(expected_root) };
    assert_eq!(report.output_root, expected_root, "{case}: output_root");
    assert_eq!(serde_json::to_value(&report.summary).unwrap(), manifest["summary"], "{case}: summary");
    assert_eq!(serde_json::to_value(&report.placed).unwrap(), manifest["placed"], "{case}: placed");
    assert_eq!(report.result.cancelled, manifest["cancelled"].as_bool().unwrap(), "{case}: cancelled");
    assert_eq!(report.result.errors.len(), manifest["errors"].as_array().unwrap().len(), "{case}: errors {:?}", report.result.errors);
    let mut written = report.result.written.clone();
    written.sort();
    assert_eq!(serde_json::to_value(written).unwrap(), manifest["written"], "{case}: written");
    assert_eq!(calls.len() as u64, manifest["progress_calls"].as_u64().unwrap(), "{case}: progress calls {calls:?}");
    assert_eq!(calls.last().map(String::as_str), manifest["last_progress_message"].as_str(), "{case}: last progress");

    let tree = &manifest["tree"];
    let actual_files = files_under(&mod_dir);
    let actual_names: Vec<String> = actual_files.iter().map(|p| rel(&mod_dir, p)).collect();
    let mut expected_names: Vec<String> = tree["files"].as_object().unwrap().keys().cloned().collect();
    expected_names.sort();
    let mut sorted_actual = actual_names.clone();
    sorted_actual.sort();
    assert_eq!(sorted_actual, expected_names, "{case}: file set");
    for (path, name) in actual_files.iter().zip(&actual_names) {
        if name.to_lowercase().ends_with(".ba2") {
            continue;
        }
        assert_eq!(sha256(path), tree["files"][name]["sha256"].as_str().unwrap(), "{case}: {name}");
    }
    let expected_archives = tree["archives"].as_object().unwrap();
    for (name, expected) in expected_archives {
        let path = mod_dir.join(name);
        let info = archive_info(&path).unwrap();
        assert_eq!(info.format, expected["info"]["format"].as_str().unwrap(), "{case}: {name} format");
        assert_eq!(u64::from(info.version), expected["info"]["version"].as_u64().unwrap(), "{case}: {name} version");
        assert_eq!(info.file_count as u64, expected["info"]["file_count"].as_u64().unwrap(), "{case}: {name} file_count");
        assert_eq!(info.compressed, expected["info"]["compressed"].as_bool().unwrap(), "{case}: {name} compressed");
        let members: BTreeMap<String, String> =
            expected["members"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect();
        assert_eq!(archive_members(&path), members, "{case}: {name} members");
    }
    assert!(!mod_dir.join(UPGRADED_DIR).exists() || expected_root != mod_dir, "{case}: upgraded dir only without replace");
}

fn golden(case: &str) {
    let Ok(parity) = std::env::var("MK_PARITY_DIR") else {
        eprintln!("MK_PARITY_DIR unset; skipping {case}");
        return;
    };
    run_case(Path::new(&parity), case);
}

#[test]
fn loose_copy() {
    golden("loose-copy");
}

#[test]
fn loose_replace() {
    golden("loose-replace");
}

#[test]
fn archived_replace() {
    golden("archived-replace");
}

#[test]
fn archived_copy() {
    golden("archived-copy");
}

#[test]
fn cancelled() {
    golden("cancelled");
}
