use fbx_native::{ExportBone, ExportScene, ExportShape, ExportSkin, FbxExportOptions, extract_fbx_meshes_from_bytes, write_fbx};

fn seam_quad() -> ExportScene {
    // Two triangles sharing an edge; vertices 1/4 and 2/3 share positions but differ in UV.
    let vertices = vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [1.0, 1.0, 0.0]];
    ExportScene {
        bones: vec![
            ExportBone { name: "Root".into(), ..Default::default() },
            ExportBone { name: "Spine".into(), parent: Some(0), translation: Some([0.0, 0.0, 2.0]), ..Default::default() },
        ],
        shapes: vec![ExportShape {
            name: "Quad".into(),
            normals: Some(vec![[0.0, 0.0, 1.0]; 6]),
            uvs: Some(vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [0.5, 0.5], [0.25, 0.75], [1.0, 1.0]]),
            triangles: vec![[0, 1, 2], [3, 5, 4]],
            skin: Some(ExportSkin {
                bone_names: vec!["Root".into(), "Spine".into()],
                weights: vec![
                    vec![(0, 1.0)],
                    vec![(0, 0.75), (1, 0.25)],
                    vec![(1, 1.0)],
                    vec![(0, 0.75), (1, 0.25)],
                    vec![(1, 1.0)],
                    vec![(1, 1.0)],
                ],
            }),
            vertices,
            material_name: "Quad_mat".into(),
            ..Default::default()
        }],
    }
}

#[test]
fn export_then_import_keeps_geometry_and_skin() {
    let options = FbxExportOptions { axis_conversion: false, ..Default::default() };
    let bytes = write_fbx(&seam_quad(), options).unwrap();
    assert_eq!(&bytes[..20], b"Kaydara FBX Binary  ");
    let meshes = extract_fbx_meshes_from_bytes(&bytes, false).unwrap();
    assert_eq!(meshes.len(), 1);
    let mesh = &meshes[0];
    assert_eq!(mesh.name, "Quad");
    assert_eq!(mesh.vertices.len(), 6);
    assert_eq!(mesh.triangles, vec![[0, 1, 2], [3, 4, 5]]);
    assert_eq!(mesh.vertices[1], [0.0, 0.0, 1.0]);
    assert_eq!(mesh.uvs[3], [0.5, 0.5]);
    assert_eq!(mesh.bone_names, vec!["Root", "Spine"]);
    assert_eq!(mesh.bone_parents, vec![-1, 0]);
    let split = mesh.vertices.iter().position(|v| *v == [0.0, 0.0, 1.0]).unwrap();
    assert!(mesh.weights[split][0] > 0.0);
    // the 0.75/0.25 vertex keeps its two influences, heaviest first
    let mixed = (0..6).find(|i| mesh.weights[*i][1] > 0.0).unwrap();
    assert_eq!(mesh.weights[mixed], [0.75, 0.25, 0.0, 0.0]);
    assert_eq!(mesh.bone_indices[mixed], [0, 1, 0, 0]);
}

#[test]
fn axis_conversion_bakes_to_z_up() {
    let bytes = write_fbx(&seam_quad(), FbxExportOptions::default()).unwrap();
    let mesh = &extract_fbx_meshes_from_bytes(&bytes, true).unwrap()[0];
    // swizzle (y,z,x) then +90 deg about X: (x,y,z) -> (y,-x,z)
    let v = mesh.vertices[1];
    assert!((v[0] - 0.0).abs() < 1e-6 && (v[1] + 1.0).abs() < 1e-6 && v[2].abs() < 1e-6, "{v:?}");
}
