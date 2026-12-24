use indexmap::IndexMap;
use nif_core_native::model::{NifFile, NifValue};
use nif_core_native::skinning::fbx_export::nif_to_export_scene;
use nif_core_native::skinning::importers::import_fbx;

fn fields<const N: usize>(items: [(&str, NifValue); N]) -> IndexMap<String, NifValue> {
    items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn xyz(x: f64, y: f64, z: f64) -> NifValue {
    NifValue::Struct(fields([("x", NifValue::Float(x)), ("y", NifValue::Float(y)), ("z", NifValue::Float(z))]))
}

fn skinned_triangle() -> NifFile {
    let mut nif = NifFile::new("fo4");
    let bone = nif.add_block("NiNode", Some(fields([("Name", NifValue::String("Pelvis".into()))])));
    let skin = nif.add_block(
        "BSSkin::Instance",
        Some(fields([("Bones", NifValue::Array(vec![NifValue::Ref(bone as i32)]))])),
    );
    let vertex = |p: (f64, f64, f64), w: f64| {
        NifValue::Struct(fields([
            ("Vertex", xyz(p.0, p.1, p.2)),
            ("Normal", xyz(0.0, 0.0, 1.0)),
            ("UV", NifValue::Struct(fields([("u", NifValue::Float(p.0)), ("v", NifValue::Float(p.1))]))),
            ("Bone Weights", NifValue::Array(vec![NifValue::Float(w)])),
            ("Bone Indices", NifValue::Array(vec![NifValue::UInt(0)])),
        ]))
    };
    nif.add_block(
        "BSTriShape",
        Some(fields([
            ("Name", NifValue::String("Tri".into())),
            ("Skin", NifValue::Ref(skin as i32)),
            ("Vertex Data", NifValue::Array(vec![vertex((0.0, 0.0, 0.0), 1.0), vertex((1.0, 0.0, 0.0), 1.0), vertex((0.0, 1.0, 0.0), 1.0)])),
            (
                "Triangles",
                NifValue::Array(vec![NifValue::Struct(fields([("v1", NifValue::UInt(0)), ("v2", NifValue::UInt(1)), ("v3", NifValue::UInt(2))]))]),
            ),
        ])),
    );
    nif
}

#[test]
fn nif_exports_to_fbx_and_reimports_with_skin() {
    let nif = skinned_triangle();
    let options = fbx_native::FbxExportOptions { axis_conversion: false, ..Default::default() };
    let scene = nif_to_export_scene(&nif, &options);
    assert_eq!(scene.shapes.len(), 1);
    assert!(scene.bones.iter().any(|b| b.name == "Pelvis"));
    assert_eq!(scene.shapes[0].material_name, "Tri_mat");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tri.fbx");
    nif_core_native::skinning::fbx_export::export_nif_to_fbx(&nif, &path, &options).unwrap();
    let sd = import_fbx(&path).unwrap();
    assert_eq!(sd.vertices.len(), 3);
    assert_eq!(sd.bone_names, vec!["Pelvis"]);
    assert_eq!(sd.weights[1][0], 1.0);
}
