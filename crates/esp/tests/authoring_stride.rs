use std::fs;

use esp_authoring_core::import::{ImportOptions, import_dir_to_plugin};

// Localized plugins carry ILSTRINGS ids near u32::MAX (DLCworkshop02: 0xFFFFE003); the parallel record decode
// must not add idx * stride to that and fail with "record stride start overflow".
#[test]
fn parallel_import_survives_high_string_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("auth");
    fs::create_dir_all(dir.join("Strings")).unwrap();
    fs::create_dir_all(dir.join("records/GLOB")).unwrap();
    fs::write(
        dir.join("plugin.yaml"),
        "format_version: 1\nplugin: Stride.esm\ngame: fo4\nheader_size: 24\nheader:\n  version: 0.95\n  num_records: 150\n  next_object_id: 000900\n  author: t\n  description: \"\"\n  masters: []\n  master_sizes: []\n  overridden_forms: []\n  version_control: 0\n  flags:\n  - MasterFile\n  - Localized\n  extra_subrecords: []\n  form_version: 131\n",
    )
    .unwrap();
    let mut ilstrings = Vec::new();
    for word in [1u32, 9, 0xFFFF_E003, 0, 5] {
        ilstrings.extend_from_slice(&word.to_le_bytes());
    }
    ilstrings.extend_from_slice(b"abcd\0");
    fs::write(dir.join("Strings/Stride_en.ILSTRINGS"), ilstrings).unwrap();
    for i in 0..150u32 {
        fs::write(
            dir.join(format!("records/GLOB/G{i} - {:06X}_Stride.esm.yaml", 0x800 + i)),
            format!("form_id: {:06X}\nversion_control: 0\nform_version: 131\neid: G{i}\nfields:\n- Value: 0.0\n", 0x800 + i),
        )
        .unwrap();
    }
    let out = tmp.path().join("Stride.esm");
    import_dir_to_plugin(&dir, &out, &ImportOptions { game: Some("fo4".into()), ..Default::default() }).unwrap();
    assert!(out.is_file());
}
