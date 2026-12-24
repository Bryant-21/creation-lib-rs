//! Converts Skyrim magic/effect NIFs the way the regen's NIF phase does for unskinned art, plus their BGSM/BGEM materials.
//! cargo run -p nif_core_native --release --example skyrim_magic_nifs -- <extracted/skyrimse> <translation maps dir>
//!     <out data dir> <meshes ns> <rel under meshes>...

use std::path::PathBuf;

use nif_core_native::convert_file::{ConvertFileOptions, convert_nif_file};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [source, maps, data, ns, nifs @ ..] = args.as_slice() else { panic!("usage: <extracted/skyrimse> <maps dir> <out data dir> <ns> <rel>...") };
    let (source, data) = (PathBuf::from(source), PathBuf::from(data));
    let options = ConvertFileOptions { translation_maps_dir: Some(PathBuf::from(maps)), source_material_dir: Some(source.clone()), ..Default::default() };
    let mut failed = false;
    for rel in nifs {
        let dst = data.join("meshes").join(ns).join(rel);
        let report = convert_nif_file(&source.join("meshes").join(rel), &dst, "skyrimse", "fo4", Some(&data.join("Materials")), &options).unwrap();
        failed |= !report.supported || !report.errors.is_empty();
        println!("{rel}: supported={} errors={:?} warnings={:?} changes={:?}", report.supported, report.errors, report.warnings, report.changes);
    }
    std::process::exit(i32::from(failed));
}
