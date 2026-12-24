//! NIF-facing skinning and `SkeletonManager::augment_from_nif` parity against recorded goldens. `MK_PARITY_DIR` is the
//! parity root; `c9a/goldens_nif.json` comes from `c9a/capture_nif_goldens.py`. Floats are IEEE bit patterns; exported NIFs
//! are compared byte-for-byte with `c9a/nif_out/*.nif`. Without the variable every test is a no-op.

use std::path::PathBuf;
use std::sync::OnceLock;

use indexmap::IndexMap;
use nif_core_native::bone_edit::skeleton::SkeletonManager;
use nif_core_native::model::{NifFile, NifValue};
use nif_core_native::skinning::importers::import_obj;
use nif_core_native::skinning::nif_export::write_skin_data_to_nif;
use nif_core_native::skinning::reference_body::{
    SKELETON_PROFILES, SkinNifError, detect_skeleton, extract_skin_data_from_nif, get_skin_bone_names,
    load_reference_body,
};
use nif_core_native::skinning::skin_data::SkinData;
use serde_json::Value;

fn parity_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("MK_PARITY_DIR")?).join("c9a"))
}

fn goldens() -> Option<&'static Value> {
    static CELL: OnceLock<Option<Value>> = OnceLock::new();
    CELL.get_or_init(|| {
        let path = parity_dir()?.join("goldens_nif.json");
        Some(serde_json::from_slice(&std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap())
    })
    .as_ref()
}

macro_rules! golden {
    () => {
        match goldens() {
            Some(g) => g,
            None => {
                eprintln!("MK_PARITY_DIR not set; skipping NIF skinning parity");
                return;
            }
        }
    };
}

fn u64s(v: &Value) -> Vec<u64> {
    v.as_array().unwrap().iter().map(|x| x.as_u64().unwrap()).collect()
}
fn i64s(v: &Value) -> Vec<i64> {
    v.as_array().unwrap().iter().map(|x| x.as_i64().unwrap()).collect()
}
fn f32_bits(v: &Value) -> Vec<u32> {
    u64s(v).into_iter().map(|b| b as u32).collect()
}
fn f64_bits(v: &Value) -> Vec<u64> {
    u64s(v)
}
fn strings(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect()
}
fn f64_of(bits: u64) -> f64 {
    f64::from_bits(bits)
}

fn bits_of_f32(it: impl IntoIterator<Item = f32>) -> Vec<u32> {
    it.into_iter().map(f32::to_bits).collect()
}

fn first_diff<T: PartialEq + std::fmt::Debug>(got: &[T], want: &[T]) -> Option<String> {
    if got.len() != want.len() {
        return Some(format!("length {} != {}", got.len(), want.len()));
    }
    got.iter().zip(want).position(|(g, w)| g != w).map(|i| format!("first difference at {i}: {:?} != {:?}", got[i], want[i]))
}

fn assert_same<T: PartialEq + std::fmt::Debug>(label: &str, got: &[T], want: &[T]) {
    if let Some(d) = first_diff(got, want) {
        panic!("{label}: {d}");
    }
}

fn assert_sd(label: &str, sd: &SkinData, want: &Value) {
    assert_same(
        &format!("{label} vertices"),
        &bits_of_f32(sd.vertices.iter().flatten().copied()),
        &f32_bits(&want["vertices"]),
    );
    assert_same(
        &format!("{label} triangles"),
        &sd.triangles.iter().flatten().map(|v| i64::from(*v)).collect::<Vec<_>>(),
        &i64s(&want["triangles"]),
    );
    assert_same(&format!("{label} normals"), &bits_of_f32(sd.normals.iter().flatten().copied()), &f32_bits(&want["normals"]));
    assert_same(&format!("{label} uvs"), &bits_of_f32(sd.uvs.iter().flatten().copied()), &f32_bits(&want["uvs"]));
    assert_same(&format!("{label} bone_names"), &sd.bone_names, &strings(&want["bone_names"]));
    assert_same(&format!("{label} weights"), &bits_of_f32(sd.weights.iter().flatten().copied()), &f32_bits(&want["weights"]));
    assert_same(
        &format!("{label} bone_indices"),
        &sd.bone_indices.iter().flatten().map(|v| i64::from(*v)).collect::<Vec<_>>(),
        &i64s(&want["bone_indices"]),
    );
    assert_same(
        &format!("{label} segment_ids"),
        &sd.segment_ids.iter().map(|v| i64::from(*v)).collect::<Vec<_>>(),
        &i64s(&want["segment_ids"]),
    );
    let want_binds = want["inv_binds"].as_array().unwrap();
    assert_eq!(sd.inv_bind_transforms.len(), want_binds.len(), "{label} inv_bind count");
    for (i, (got, want)) in sd.inv_bind_transforms.iter().zip(want_binds).enumerate() {
        assert_same(&format!("{label} inv_bind {i}"), &bits_of_f32(got.iter().flatten().copied()), &f32_bits(want));
    }
    let want_segs = want["segments"].as_array().unwrap();
    assert_eq!(sd.segments.len(), want_segs.len(), "{label} segment count");
    for (i, (got, want)) in sd.segments.iter().zip(want_segs).enumerate() {
        assert_eq!(got.start_index, want["start_index"].as_i64().unwrap(), "{label} seg {i} start");
        assert_eq!(got.num_primitives, want["num_primitives"].as_i64().unwrap(), "{label} seg {i} prims");
        assert_eq!(got.user_index, want["user_index"].as_i64().unwrap(), "{label} seg {i} user");
        let want_subs = want["sub"].as_array().unwrap();
        assert_eq!(got.sub_segments.len(), want_subs.len(), "{label} seg {i} sub count");
        for (j, (g, w)) in got.sub_segments.iter().zip(want_subs).enumerate() {
            assert_eq!(g.start_index, w[0].as_i64().unwrap(), "{label} seg {i}.{j} start");
            assert_eq!(g.num_primitives, w[1].as_i64().unwrap(), "{label} seg {i}.{j} prims");
            assert_eq!(g.user_index, w[2].as_i64().unwrap(), "{label} seg {i}.{j} user");
            assert_eq!(u64::from(g.bone_id), w[3].as_u64().unwrap(), "{label} seg {i}.{j} bone_id");
            assert_same(&format!("{label} seg {i}.{j} cuts"), &bits_of_f32(g.cut_offsets.iter().copied()), &f32_bits(&w[4]));
        }
    }
    assert_eq!(sd.ssf_file, want["ssf_file"].as_str().unwrap(), "{label} ssf");
    match (&sd.vertex_colors, &want["vertex_colors"]) {
        (None, Value::Null) => {}
        (Some(got), want) if !want.is_null() => {
            assert_same(&format!("{label} vertex_colors"), &bits_of_f32(got.iter().flatten().copied()), &f32_bits(want));
        }
        (got, want) => panic!("{label} vertex_colors presence: got {} want {}", got.is_some(), !want.is_null()),
    }
    assert_same(&format!("{label} bone_parents"), &sd.bone_parents, &i64s(&want["bone_parents"]).iter().map(|v| *v as i32).collect::<Vec<_>>());
    if !sd.weights.is_empty() {
        assert_eq!(sd.weights[0].len() as u64, want["n_slots"].as_u64().unwrap(), "{label} slots");
    }
}

fn norm(msg: &str) -> String {
    msg.replace('\\', "/")
}

fn assert_error(label: &str, got: &SkinNifError, want: &Value) {
    let kind = want["error"].as_str().unwrap();
    match (got, kind) {
        (SkinNifError::NotFound(_), "not_found") | (SkinNifError::Invalid(_), "ValueError") => {}
        _ => panic!("{label}: error kind {got:?} vs {kind}"),
    }
    assert_eq!(norm(&got.to_string()), norm(want["message"].as_str().unwrap()), "{label} message");
}

fn assert_result(label: &str, got: Result<SkinData, SkinNifError>, want: &Value) {
    match (got, want.get("ok")) {
        (Ok(sd), Some(ok)) => assert_sd(label, &sd, ok),
        (Err(e), None) => assert_error(label, &e, want),
        (Ok(_), None) => panic!("{label}: expected error {}", want["error"]),
        (Err(e), Some(_)) => panic!("{label}: unexpected error {e}"),
    }
}

fn apply_mutation(nif: &mut NifFile, mutation: &Value) {
    let Some(steps) = mutation.as_array() else { return };
    for step in steps {
        match step["kind"].as_str().unwrap() {
            "set_transform" => {
                let block = step["block"].as_u64().unwrap() as usize;
                let t = f64_bits(&step["translation"]);
                let r = f64_bits(&step["rotation"]);
                let mut translation = IndexMap::new();
                for (k, v) in ["x", "y", "z"].into_iter().zip(&t) {
                    translation.insert(k.to_string(), NifValue::Float(f64_of(*v)));
                }
                let mut rotation = IndexMap::new();
                for (k, v) in ["m11", "m12", "m13", "m21", "m22", "m23", "m31", "m32", "m33"].into_iter().zip(&r) {
                    rotation.insert(k.to_string(), NifValue::Float(f64_of(*v)));
                }
                nif.blocks[block].set_field("Translation", NifValue::Struct(translation));
                nif.blocks[block].set_field("Rotation", NifValue::Struct(rotation));
                nif.blocks[block].set_field("Scale", NifValue::Float(f64_of(step["scale"].as_u64().unwrap())));
            }
            "inject_dismember" => {
                let shape = step["shape_block"].as_u64().unwrap() as usize;
                let uint = |v: &Value| NifValue::UInt(v.as_u64().unwrap());
                let strukt = |pairs: Vec<(&str, NifValue)>| {
                    NifValue::Struct(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect::<IndexMap<_, _>>())
                };
                let parts = step["parts"].as_array().unwrap();
                let sp_partitions = parts
                    .iter()
                    .map(|p| {
                        let tris = p["local_tris"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|t| strukt(vec![("v1", uint(&t[0])), ("v2", uint(&t[1])), ("v3", uint(&t[2]))]))
                            .collect();
                        strukt(vec![
                            ("Vertex Map", NifValue::Array(p["vertex_map"].as_array().unwrap().iter().map(uint).collect())),
                            ("Triangles", NifValue::Array(tris)),
                        ])
                    })
                    .collect();
                let sp = nif.add_block("NiSkinPartition", Some(IndexMap::from([("Partitions".to_string(), NifValue::Array(sp_partitions))])));
                let body_parts = parts
                    .iter()
                    .map(|p| strukt(vec![("Part Flag", NifValue::UInt(1)), ("Body Part", uint(&p["body_part"]))]))
                    .collect();
                let dis = nif.add_block(
                    "BSDismemberSkinInstance",
                    Some(IndexMap::from([
                        ("Partitions".to_string(), NifValue::Array(body_parts)),
                        ("Skin Partition".to_string(), NifValue::Ref(sp as i32)),
                    ])),
                );
                nif.blocks[shape].set_field("Skin", NifValue::Ref(dis as i32));
            }
            other => panic!("unknown mutation {other}"),
        }
    }
}

fn load(path: &str, mutation: &Value) -> NifFile {
    let mut nif = NifFile::load(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    apply_mutation(&mut nif, mutation);
    nif
}

#[test]
fn skeleton_profiles_and_detect_parity() {
    let g = golden!();
    let want = g["profiles"].as_object().unwrap();
    assert_eq!(SKELETON_PROFILES.len(), want.len());
    for (game, profiles) in SKELETON_PROFILES {
        let want_profiles = want[*game].as_array().unwrap();
        assert_eq!(profiles.len(), want_profiles.len(), "{game} profile count");
        for (p, w) in profiles.iter().zip(want_profiles) {
            assert_eq!(p.key, w["key"].as_str().unwrap());
            assert_eq!(p.display_name, w["display_name"].as_str().unwrap());
            assert_eq!(p.category, w["category"].as_str().unwrap());
            assert_eq!(p.skeleton_hkx, w["skeleton_hkx"].as_str().unwrap());
            assert_eq!(p.skeleton_nif, w["skeleton_nif"].as_str().unwrap());
            let pairs = |v: &Value| -> Vec<(String, String)> {
                v.as_array().unwrap().iter().map(|e| (e[0].as_str().unwrap().into(), e[1].as_str().unwrap().into())).collect()
            };
            let owned = |s: &[(&str, &str)]| -> Vec<(String, String)> { s.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect() };
            assert_eq!(owned(p.variant_labels), pairs(&w["variant_labels"]), "{} variant labels", p.key);
            assert_eq!(owned(p.body_parts), pairs(&w["body_parts"]), "{} body parts", p.key);
            assert_eq!(p.bone_signatures.iter().map(|s| s.to_string()).collect::<Vec<_>>(), strings(&w["bone_signatures"]));
        }
    }
    for case in g["detect"].as_array().unwrap() {
        let bones = strings(&case["bones"]);
        let got = detect_skeleton(&bones, case["game"].as_str().unwrap());
        assert_eq!(got, case["expected"].as_str(), "detect {bones:?}");
    }
}

#[test]
fn import_obj_parity() {
    let g = golden!();
    let dir = parity_dir().unwrap().join("obj");
    for case in g["obj"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let path = dir.join(if name == "missing" { "nope.obj".to_string() } else { format!("{name}.obj") });
        assert_result(&format!("obj {name}"), import_obj(&path), &case["result"]);
    }
}

#[test]
fn extract_skin_data_parity() {
    let g = golden!();
    for case in g["import"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let path = case["path"].as_str().unwrap();
        let got = if !std::path::Path::new(path).exists() {
            Err(SkinNifError::NotFound(format!("NIF file not found: {path}")))
        } else {
            let nif = load(path, &case["mutation"]);
            extract_skin_data_from_nif(&nif, path)
        };
        assert_result(&format!("import {id}"), got, &case["result"]);
    }
}

#[test]
fn skin_bone_names_parity() {
    let g = golden!();
    for case in g["skin_bone_names"].as_array().unwrap() {
        let nif = NifFile::load(case["path"].as_str().unwrap()).unwrap();
        for shape in case["shapes"].as_array().unwrap() {
            let block = &nif.blocks[shape[0].as_u64().unwrap() as usize];
            assert_eq!(get_skin_bone_names(&nif, block), strings(&shape[1]), "{}", case["path"]);
        }
    }
}

#[test]
fn load_reference_body_parity() {
    let g = golden!();
    for case in g["reference_body"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let parts: Option<Vec<String>> = case["parts"].as_array().map(|_| strings(&case["parts"]));
        let parts_ref: Option<Vec<&str>> = parts.as_ref().map(|p| p.iter().map(String::as_str).collect());
        let got = load_reference_body(
            std::path::Path::new(case["root"].as_str().unwrap()),
            case["game"].as_str().unwrap(),
            case["skeleton"].as_str().unwrap(),
            case["gender"].as_str().unwrap(),
            parts_ref.as_deref(),
        );
        assert_result(&format!("reference_body {id}"), got, &case["result"]);
    }
}

fn apply_edit(sd: &mut SkinData, edit: &Value) {
    let param = |k: &str| edit[k].as_u64().unwrap() as usize;
    match edit["kind"].as_str().unwrap() {
        "none" => {}
        "perturb" => {
            for i in 0..sd.num_vertices() {
                if i % param("mod") == 0 {
                    sd.weights[i].reverse();
                    sd.bone_indices[i].reverse();
                }
                if i % 7 == 0 {
                    sd.weights[i][1] = 0.0;
                }
            }
        }
        "foreign_bone" => {
            let gi = sd.bone_names.len() as i32;
            sd.bone_names.push(edit["name"].as_str().unwrap().to_string());
            if edit["with_inv_bind"].as_bool().unwrap() {
                let m = |v: f64| v as f32;
                sd.inv_bind_transforms.push([
                    [m(0.9), m(0.1), m(0.0), m(1.5)],
                    [m(-0.1), m(0.9), m(0.2), m(-2.5)],
                    [m(0.0), m(-0.2), m(0.95), m(3.25)],
                    [0.0, 0.0, 0.0, 1.0],
                ]);
            }
            for i in (0..param("range_end")).step_by(param("stride")) {
                sd.bone_indices[i][3] = gi;
                sd.weights[i][3] = 0.2f64 as f32;
            }
        }
        "repaint" => {
            for s in &mut sd.segment_ids[param("start")..param("end")] {
                *s = param("segment") as i32;
            }
        }
        "clear_segments" => {
            sd.segments.clear();
            let run = param("run");
            sd.segment_ids = (0..sd.num_triangles()).map(|i| ((i / run) % 5 + 30) as i32).collect();
        }
        other => panic!("unknown edit {other}"),
    }
}

#[test]
fn write_skin_data_to_nif_parity() {
    let g = golden!();
    let dir = parity_dir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    for case in g["export"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        assert!(case.get("error").is_none(), "{id}: golden capture failed: {}", case["message"]);
        let mut nif = load(case["path"].as_str().unwrap(), &case["mutation"]);
        let mut sd = extract_skin_data_from_nif(&nif, id).unwrap();
        apply_edit(&mut sd, &case["edit"]);
        let out = tmp.path().join(format!("{id}.nif"));
        write_skin_data_to_nif(&mut nif, &mut sd, &out).unwrap_or_else(|e| panic!("{id}: {e}"));

        assert_sd(&format!("export {id} after"), &sd, &case["after"]);
        let got = std::fs::read(&out).unwrap();
        let want = std::fs::read(dir.join(case["out_file"].as_str().unwrap())).unwrap();
        if got != want {
            let at = got.iter().zip(&want).position(|(a, b)| a != b);
            panic!("{id}: exported NIF differs (len {} vs {}, first byte difference {at:?})", got.len(), want.len());
        }
    }
}

#[test]
fn write_skin_data_to_nif_unskinned_shape_keeps_file_unchanged() {
    let g = golden!();
    assert_eq!(g["export_unskinned_bone"]["ok"], Value::Bool(true));
    let Some(extracted) = std::env::var_os("FO4_EXTRACTED_DIR") else {
        eprintln!("skipped write_skin_data_to_nif_unskinned_shape_keeps_file_unchanged: FO4_EXTRACTED_DIR is not set");
        return;
    };
    let path = std::path::Path::new(&extracted).join("Meshes/Props/hightech/hightechlight01.nif").to_string_lossy().into_owned();
    if !std::path::Path::new(&path).is_file() {
        eprintln!("skipped write_skin_data_to_nif_unskinned_shape_keeps_file_unchanged: {path} is missing");
        return;
    }
    let mut nif = NifFile::load(&path).unwrap();
    let mut sd = extract_skin_data_from_nif(&nif, &path).unwrap();
    sd.bone_names.push("HighTechLight01".into());
    sd.weights[0][0] = 1.0;
    sd.bone_indices[0][0] = 0;
    let tmp = tempfile::tempdir().unwrap();
    write_skin_data_to_nif(&mut nif, &mut sd, &tmp.path().join("out.nif")).unwrap();
    let want = std::fs::read(parity_dir().unwrap().join("nif_out/light_unskinned_bone.nif")).unwrap();
    assert!(std::fs::read(tmp.path().join("out.nif")).unwrap() == want);
}

#[test]
fn skeleton_augment_from_nif_parity() {
    let g = golden!();
    let a = &g["augment"];
    let names = strings(&a["base_names"]);
    let n = names.len();
    let parents: Vec<i32> = i64s(&a["base_parents"]).into_iter().map(|p| p as i32).collect();
    let chunks = |v: &Value, k: usize| -> Vec<Vec<f64>> { f64_bits(v).chunks(k).map(|c| c.iter().map(|b| f64_of(*b)).collect()).collect() };
    let trans: Vec<[f64; 3]> = chunks(&a["base_trans"], 3).iter().map(|c| [c[0], c[1], c[2]]).collect();
    let rots: Vec<[f64; 4]> = chunks(&a["base_rot"], 4).iter().map(|c| [c[0], c[1], c[2], c[3]]).collect();
    let scales: Vec<[f64; 3]> = chunks(&a["base_scales"], 3).iter().map(|c| [c[0], c[1], c[2]]).collect();
    assert_eq!((trans.len(), rots.len(), scales.len()), (n, n, n));

    let mut sm = SkeletonManager::new(names, parents, trans, rots, scales);
    let path = std::path::Path::new(a["path"].as_str().unwrap());
    let added = sm.augment_from_nif_path(path).unwrap();
    assert_eq!(added as u64, a["added"].as_u64().unwrap());
    assert_eq!(sm.bone_names, strings(&a["bone_names"]));
    assert_eq!(sm.parent_indices, i64s(&a["parent_indices"]).into_iter().map(|p| p as i32).collect::<Vec<_>>());
    let flat = |rows: &[Vec<f64>]| -> Vec<u64> { rows.iter().flatten().map(|v| v.to_bits()).collect() };
    assert_same("trans", &flat(&sm.ref_translations.iter().map(|v| v.to_vec()).collect::<Vec<_>>()), &f64_bits(&a["trans"]));
    assert_same("rot", &flat(&sm.ref_rotations.iter().map(|v| v.to_vec()).collect::<Vec<_>>()), &f64_bits(&a["rot"]));
    assert_same("scales", &flat(&sm.ref_scales.iter().map(|v| v.to_vec()).collect::<Vec<_>>()), &f64_bits(&a["scales"]));
    for (name, want) in a["children"].as_object().unwrap() {
        assert_eq!(sm.get_children(name), strings(want), "children of {name}");
    }
    for (name, want) in a["world"].as_object().unwrap() {
        let (t, r) = sm.get_bone_world_transform(name).unwrap();
        assert_same(&format!("world t {name}"), &t.iter().map(|v| v.to_bits()).collect::<Vec<_>>(), &f64_bits(&want["t"]));
        assert_same(&format!("world r {name}"), &r.iter().flatten().map(|v| v.to_bits()).collect::<Vec<_>>(), &f64_bits(&want["r"]));
    }
    assert_eq!(sm.augment_from_nif_path(path).unwrap() as u64, a["second_call_added"].as_u64().unwrap());
}
