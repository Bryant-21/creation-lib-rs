use std::path::PathBuf;

use nif_core_native::convert_file::{
    ConvertFileOptions, convert_nif_file, load_skyrim_material_source_nif, skyrim_naked_feet_material_names,
};
use nif_core_native::model::{NifFile, NifValue};
use nif_core_native::skeleton_repose::{collect_bind_matrices_by_name, skeleton_bind_offsets};

fn number(value: &NifValue) -> f64 {
    match value {
        NifValue::Float(value) => *value,
        NifValue::UInt(value) => *value as f64,
        NifValue::Int(value) => *value as f64,
        _ => panic!("expected numeric skin value: {value:?}"),
    }
}

#[test]
#[ignore = "requires Oblivion mesh probe and extracted Fallout 4 assets"]
fn oblivion_outfits_rebind_to_fo4_and_extract_first_person_arms() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = root.join("tmp/horse-probe/source/meshes");
    let skeleton_path = root.join("extracted/fo4/meshes/actors/character/characterassets/skeleton.nif");
    let skeleton = NifFile::load(&skeleton_path).unwrap();
    let first_skeleton = NifFile::load(root.join("extracted/fo4/meshes/actors/character/_1stperson/characterassets/skeleton.nif")).unwrap();
    let output = tempfile::tempdir().unwrap();
    let options = ConvertFileOptions {
        translation_maps_dir: Some(root.join("crates/conversion/src/embedded/translation_maps")),
        target_skeleton: Some(skeleton_path), ..Default::default()
    };
    for (relative, arms) in [
        ("armor/iron/m/cuirass.nif", true), ("armor/iron/f/cuirass.nif", true),
        ("armor/iron/m/gauntlets.nif", true), ("armor/iron/f/gauntlets.nif", true),
        ("armor/iron/m/greaves.nif", false), ("armor/iron/f/greaves.nif", false),
        ("armor/iron/m/boots.nif", false), ("armor/iron/f/boots.nif", false),
        ("clothes/robemagearch/m/robemagearch.nif", true),
        ("clothes/upperclass/ucshirthighway/f/shirt.nif", true),
        ("armor/iron/m/helmet.nif", false), ("clothes/robemagearch/hood.nif", false),
        ("clothes/ring/ringsilver.nif", true), ("clothes/amulet/thornblademedallion.nif", false),
    ] {
        let destination = output.path().join(relative);
        let report = convert_nif_file(&source.join(relative), &destination, "oblivion", "fo4", Some(&output.path().join("materials")), &options).unwrap();
        assert!(report.supported && report.errors.is_empty(), "{relative}: {report:?}");
        assert!(report.shapes_skinned > 0, "{relative}: {report:?}");
        assert_eq!(report.bones_dropped_unmapped, 0, "{relative}: {report:?}");
        let mesh = NifFile::load(&destination).unwrap();
        let binds = collect_bind_matrices_by_name(&mesh);
        let offsets = skeleton_bind_offsets(&skeleton, &binds);
        assert!(!binds.is_empty());
        assert_eq!(offsets.len(), binds.len(), "unmatched bones: {relative}");
        let maximum = offsets.iter().flatten().map(|v| v.abs()).fold(0.0, f64::max);
        assert!(maximum < 0.001, "{relative}: bind offset {maximum}");
        let first = nif_core_native::skin::first_person::outfit_first_person(&mesh, &first_skeleton);
        assert_eq!(first.is_some(), arms, "{relative}");
        if let Some(mut first) = first {
            let path = destination.with_file_name("first.nif");
            first.save(Some(path.clone())).unwrap();
            let first = NifFile::load(path).unwrap();
            let binds = collect_bind_matrices_by_name(&first);
            assert!(!binds.is_empty());
            let names: std::collections::HashSet<_> = first_skeleton.blocks.iter().filter_map(|b| match b.get_field("Name") { Some(NifValue::String(name)) => Some(name.to_ascii_lowercase()), _ => None }).collect();
            let missing: Vec<_> = binds.keys().filter(|name| !names.contains(&name.to_ascii_lowercase())).collect();
            assert!(missing.is_empty(), "{relative}: missing first-person bones {missing:?}");
        }
        eprintln!("{relative}: {} shapes, {} vertices, {} binds, residual {maximum}", report.shapes_skinned, report.vertices_repacked, binds.len());
    }
}

#[test]
#[ignore = "requires extracted Skyrim SE and Fallout 4 game assets"]
fn skyrim_skinned_hair_materials_keep_source_shader_block_ids() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = tempfile::tempdir().unwrap();
    let options = ConvertFileOptions {
        translation_maps_dir: Some(root.join("crates/conversion/src/embedded/translation_maps")),
        target_skeleton: Some(
            root.join("extracted/fo4/meshes/actors/character/characterassets/skeleton.nif"),
        ),
        source_material_dir: Some(root.join("extracted/skyrimse")),
        ..Default::default()
    };
    for relative in [
        "actors/character/character assets/hair/hairshorthumanf.nif",
        "actors/dlc02/spider_poison/characterassets/expspiderfireinv.nif",
        "clutter/books/spelltomeconjurationlowpoly.nif",
        "dlc01/architecture/snowelfruins/dlc01sebf_column01.nif",
        "armor/nordplate/nordcuirassm_1.nif",
        "clothes/monk/monkrobes_1.nif",
        "actors/draugr/character assets/dlc01/skeletonwarrior.nif",
        "actors/dragon/dragontundra.nif",
        "actors/character/character assets/hair/khajiitmalehair01.nif",
        "actors/dwarvenspherecenturion/character assets/spherecenturion.nif",
        "actors/frostbitespider/character assets/frostbitespider.nif",
        "_resourcepack/landscape/trees/treewhiteelephantpalm01.nif",
        "_resourcepack/landscape/plants/agave01.nif",
        "animobjects/animobjectdrinkpotion.nif",
        "animobjects/animobjectbucket.nif",
    ] {
        let source = root.join("extracted/skyrimse/meshes").join(relative);
        let stem = source.file_stem().unwrap().to_string_lossy().into_owned();
        let source_nif = load_skyrim_material_source_nif(&source).unwrap();
        let reserved = source_nif
            .blocks
            .iter()
            .flat_map(|block| {
                // A glow-shader lighting block converts to a BGEM.
                let extensions: &[&str] = match block.type_name.as_str() {
                    "BSLightingShaderProperty" => &["bgsm", "bgem"],
                    "BSEffectShaderProperty" => &["bgem"],
                    _ => &[],
                };
                extensions.iter().map(|extension| format!("{stem}_{}.{extension}", block.block_id)).collect::<Vec<_>>()
            })
            .chain(
                skyrim_naked_feet_material_names(&source_nif, &source, &root.join("extracted/skyrimse"), false)
                    .into_iter()
                    .map(|name| format!("{stem}_{name}")),
            )
            .collect::<Vec<_>>();
        let report = convert_nif_file(
            &source,
            &output.path().join(relative),
            "skyrimse",
            "fo4",
            Some(&output.path().join("materials")),
            &options,
        )
        .unwrap();
        assert!(report.errors.is_empty(), "{relative}: {report:?}");
        let names = report
            .emitted_bgsms
            .iter()
            .map(|path| PathBuf::from(path).file_name().unwrap().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let unreserved = names.iter().filter(|name| !reserved.contains(name)).collect::<Vec<_>>();
        assert!(unreserved.is_empty(), "{relative}: unreserved {unreserved:?}, reserved {reserved:?}");
        let wearable = relative.starts_with("armor/") || relative.starts_with("clothes/");
        assert_eq!(names.iter().any(|name| name.contains("_feet_")), wearable, "{relative}: {names:?}");
        let converted = NifFile::load(output.path().join(relative)).unwrap();
        let has_feet_shape = converted.blocks.iter().any(|block| {
            matches!(block.get_field("Name"), Some(NifValue::String(name)) if name.starts_with("FootMale_Big"))
        });
        assert_eq!(has_feet_shape, wearable, "{relative}: naked feet belong only on armour/clothing bodies");
    }
}

#[test]
#[ignore = "requires extracted Skyrim SE and Fallout 4 game assets"]
fn skyrim_outfit_variants_keep_valid_skin_after_fo4_save_reload() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let skeleton_path =
        root.join("extracted/fo4/meshes/actors/character/characterassets/skeleton.nif");
    let skeleton = NifFile::load(&skeleton_path).unwrap();
    let first_skeleton_path =
        root.join("extracted/fo4/meshes/actors/character/_1stperson/characterassets/skeleton.nif");
    let first_skeleton = NifFile::load(&first_skeleton_path).unwrap();
    let output = tempfile::tempdir().unwrap();
    let options = ConvertFileOptions {
        translation_maps_dir: Some(
            root.join("crates/conversion/src/embedded/translation_maps"),
        ),
        target_skeleton: Some(skeleton_path),
        ..Default::default()
    };

    for (relative, first_person) in [
        ("armor/iron/male/cuirasslight_1.nif", false),
        ("armor/iron/f/cuirasslight_1.nif", false),
        ("armor/iron/male/1stpersoncuirasslight_1.nif", true),
        ("armor/iron/f/1stpersoncuirasslight_1.nif", true),
        ("armor/dragonbone/dragonbonegauntlets_1.nif", false),
        ("armor/dragonbone/dragonbonegauntlets_1.nif", true),
        ("armor/dragonbone/dragonbonegauntletsf_1.nif", false),
        ("armor/dragonbone/dragonbonegauntletsf_1.nif", true),
    ] {
        let mut options = options.clone();
        if first_person {
            options.target_skeleton = Some(first_skeleton_path.clone());
        }
        let destination = output
            .path()
            .join(if first_person { "first" } else { "third" })
            .join(relative);
        let report = convert_nif_file(
            &root.join("extracted/skyrimse/meshes").join(relative),
            &destination,
            "skyrimse",
            "fo4",
            Some(&output.path().join("materials")),
            &options,
        )
        .unwrap();
        assert!(report.supported, "{relative}: {report:?}");
        assert!(report.errors.is_empty(), "{relative}: {report:?}");
        assert!(report.shapes_skinned > 0, "{relative}: {report:?}");
        let mesh = NifFile::load(&destination).unwrap();
        let binds = collect_bind_matrices_by_name(&mesh);
        assert!(!binds.is_empty(), "{relative}");
        let expected_skeleton = if first_person {
            &first_skeleton
        } else {
            &skeleton
        };
        let offsets = skeleton_bind_offsets(expected_skeleton, &binds);
        assert_eq!(offsets.len(), binds.len(), "unmatched bones in {relative}");
        let maximum = offsets
            .iter()
            .flatten()
            .map(|v| v.abs())
            .fold(0.0, f64::max);
        assert!(maximum < 0.001, "{relative}: bind offset {maximum}");
        let mut vertices = 0;
        for shape in mesh
            .blocks
            .iter()
            .filter(|block| block.type_name == "BSSubIndexTriShape")
        {
            let Some(NifValue::Ref(skin_id)) = shape.get_field("Skin") else {
                panic!("missing skin in {relative}");
            };
            let Some(NifValue::Array(bones)) = mesh.blocks[*skin_id as usize].get_field("Bones")
            else {
                panic!("missing bones in {relative}");
            };
            let Some(NifValue::Array(data)) = shape.get_field("Vertex Data") else {
                panic!("missing vertices in {relative}");
            };
            vertices += data.len();
            for vertex in data {
                let NifValue::Struct(fields) = vertex else {
                    panic!("vertex encoding");
                };
                let NifValue::Array(weights) = &fields["Bone Weights"] else {
                    panic!("weight encoding");
                };
                let NifValue::Array(indices) = &fields["Bone Indices"] else {
                    panic!("index encoding");
                };
                assert_eq!(weights.len(), 4);
                assert_eq!(indices.len(), 4);
                let total: f64 = weights.iter().map(number).sum();
                assert!(
                    (total - 1.0).abs() < 0.002,
                    "{relative}: weight sum {total}"
                );
                for (weight, index) in weights.iter().zip(indices) {
                    assert!((0.0..=1.0).contains(&number(weight)), "{relative}");
                    if number(weight) > 0.0 {
                        assert!((number(index) as usize) < bones.len(), "{relative}");
                    }
                }
            }
        }
        assert_eq!(vertices, report.vertices_repacked, "{relative}");
        eprintln!(
            "{relative}: {} shapes, {vertices} vertices, {} binds, target residual {maximum:.6}",
            report.shapes_skinned,
            binds.len()
        );
    }
}
