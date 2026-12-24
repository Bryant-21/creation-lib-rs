#![cfg(feature = "game-data")]
//! Port of creation_lib/material_tools/tests/test_texture_upgrader.py.

use std::collections::BTreeSet;
use std::path::Path;

use bsarchive_native::archive_api::{archive_info, extract_one_impl, list_archive_files, pack_archive_impl};
use material_upgrade_native::mod_upgrade::{Placed, place_outputs};

fn write(path: &Path, data: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

fn members(archive: &Path) -> BTreeSet<String> {
    list_archive_files(archive).unwrap().into_iter().map(|n| n.replace('\\', "/").to_lowercase()).collect()
}

fn keys(list: &[&str]) -> Vec<String> {
    list.iter().map(ToString::to_string).collect()
}

#[test]
fn outputs_follow_how_the_mod_ships() {
    let tmp = tempfile::tempdir().unwrap();
    let mod_dir = tmp.path().join("MyMod");
    write(&mod_dir.join("MyMod.esp"), b"x");
    write(&mod_dir.join("materials/loose/thing.bgsm"), b"old");
    let packed = tmp.path().join("packed");
    write(&packed.join("meshes/a.nif"), b"old");
    pack_archive_impl(&packed, &mod_dir.join("MyMod - Main.ba2"), "fo4", true, 1, false, None, None, vec![], vec![]).unwrap();

    let staging = tmp.path().join("staging");
    for key in ["materials/loose/thing.bgsm", "meshes/a.nif", "meshes/b.nif"] {
        write(&staging.join(key), b"new");
    }
    directxtex_native::write_dds_rgba_image(&staging.join("textures/new_r.dds"), 4, 4, &[0u8; 64], "BC1_UNORM", true).unwrap();

    let out = mod_dir.join("upgraded");
    let all = keys(&["materials/loose/thing.bgsm", "meshes/a.nif", "meshes/b.nif", "textures/new_r.dds"]);
    let placed = place_outputs(&staging, &all, &mod_dir, &out).unwrap();

    assert_eq!(std::fs::read(out.join("materials/loose/thing.bgsm")).unwrap(), b"new", "loose stays loose");
    assert_eq!(placed, Placed { loose: 1, archives: keys(&["MyMod - Main.ba2", "MyMod - Textures.ba2"]) });
    let main = out.join("MyMod - Main.ba2");
    assert_eq!(members(&main), BTreeSet::from(["meshes/a.nif".to_string(), "meshes/b.nif".to_string()]));
    assert_eq!(extract_one_impl(&main, "meshes/a.nif").unwrap(), b"new");
    assert_eq!(archive_info(&out.join("MyMod - Textures.ba2")).unwrap().format, "fo4_dx10");
    assert_eq!(members(&mod_dir.join("MyMod - Main.ba2")), BTreeSet::from(["meshes/a.nif".to_string()]), "the mod is untouched without replace");
}
