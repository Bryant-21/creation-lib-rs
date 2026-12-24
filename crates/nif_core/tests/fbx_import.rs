use nif_core_native::skinning::importers::import_fbx;

#[test]
fn import_fbx_merges_skin_data() {
    let scene = fbx_native::ExportScene {
        bones: vec![
            fbx_native::ExportBone { name: "Root".into(), ..Default::default() },
            fbx_native::ExportBone { name: "Arm".into(), parent: Some(0), ..Default::default() },
        ],
        shapes: vec![fbx_native::ExportShape {
            name: "Tri".into(),
            vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            triangles: vec![[0, 1, 2]],
            skin: Some(fbx_native::ExportSkin {
                bone_names: vec!["Root".into(), "Arm".into()],
                weights: vec![vec![(0, 1.0)], vec![(1, 1.0)], vec![(0, 0.5), (1, 0.5)]],
            }),
            ..Default::default()
        }],
    };
    let bytes = fbx_native::write_fbx(&scene, fbx_native::FbxExportOptions { axis_conversion: false, ..Default::default() }).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tri.fbx");
    std::fs::write(&path, bytes).unwrap();

    let sd = import_fbx(&path).unwrap();
    assert_eq!(sd.vertices.len(), 3);
    assert_eq!(sd.triangles, vec![[0, 1, 2]]);
    assert_eq!(sd.bone_names, vec!["Root", "Arm"]);
    assert_eq!(sd.bone_parents, vec![-1, 0]);
    assert_eq!(sd.segment_ids, vec![-1]);
    assert_eq!(sd.weights[2], vec![0.5, 0.5, 0.0, 0.0]);
    assert!(import_fbx(&dir.path().join("missing.fbx")).is_err());
}
