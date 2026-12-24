//! Converts Skyrim armour NIFs with the regen's `convert_nifs_v2` skin options.
//! cargo run -p nif_core_native --example skyrim_outfit_convert -- <extracted/skyrimse> <extracted/fo4> <maps dir> <out data dir> <ns> [1p:]<rel>...
//! `GAME` names another source game; `FEMALE` (any value) fits the models to the female body, as the regen does for female add-ons.

use std::path::PathBuf;

use nif_core_native::convert_file::{ConvertFileOptions, convert_nif_file};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (source, fo4, maps, data, ns) =
        (PathBuf::from(&args[1]), PathBuf::from(&args[2]), PathBuf::from(&args[3]), PathBuf::from(&args[4]), &args[5]);
    for nif in &args[6..] {
        let first = nif.starts_with("1p:");
        let rel = nif.trim_start_matches("1p:");
        let skeleton = if first { "meshes/actors/character/_1stperson/characterassets/skeleton.nif" } else { "meshes/actors/character/characterassets/skeleton.nif" };
        let dst = data.join(format!("Meshes/{ns}/{}{rel}", if first { "FirstPerson/" } else { "" }));
        let options = ConvertFileOptions {
            translation_maps_dir: Some(maps.clone()),
            target_skeleton: Some(fo4.join(skeleton)),
            source_material_dir: Some(source.clone()),
            female_model: std::env::var_os("FEMALE").is_some(),
            ..Default::default()
        };
        let report = convert_nif_file(&source.join("meshes").join(rel), &dst, &std::env::var("GAME").unwrap_or_else(|_| "skyrimse".into()), "fo4", Some(&data.join("Materials")), &options).unwrap();
        println!("{rel}: supported={} skinned={} errors={:?} warnings={:?}", report.supported, report.shapes_skinned, report.errors, report.warnings);
        for change in &report.changes {
            println!("  {change}");
        }
    }
}
