//! Skinning and bone_edit bit-exact parity against recorded goldens. `MK_PARITY_DIR` is the parity root; `c9a/goldens.json`
//! comes from `c9a/capture_goldens.py`. Floats are stored as IEEE bit patterns (u32 for f32, u64 for f64). Without the
//! variable every test is a no-op.

use std::collections::{HashMap, HashSet};

use nif_core_native::bone_edit::bone_classifier::{BoneCategory, BoneClassifier};
use nif_core_native::bone_edit::ik_solver::{TwoBoneChain, solve_two_bone_ik, world_rot_delta_to_local};
use nif_core_native::bone_edit::pose::PoseDelta;
use nif_core_native::bone_edit::quat_util as qu;
use nif_core_native::bone_edit::skeleton::SkeletonManager;
use nif_core_native::skinning::brushes::{self, Brush, MirrorSide, PaintMode};
use nif_core_native::skinning::partitions as parts;
use nif_core_native::skinning::skin_data::{SegmentInfo, SkinData, SubSegmentInfo};
use nif_core_native::skinning::{normalize_weights, transfer_weights};
use serde_json::Value;

fn goldens() -> Option<Value> {
    let dir = std::path::PathBuf::from(std::env::var_os("MK_PARITY_DIR")?).join("c9a");
    let path = dir.join("goldens.json");
    Some(serde_json::from_slice(&std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap())
}

macro_rules! golden {
    () => {
        match goldens() {
            Some(g) => g,
            None => {
                eprintln!("MK_PARITY_DIR not set; skipping skinning parity");
                return;
            }
        }
    };
}

fn flat(v: &Value, out: &mut Vec<u64>) {
    match v {
        Value::Array(a) => a.iter().for_each(|x| flat(x, out)),
        Value::Number(n) => out.push(n.as_u64().unwrap_or_else(|| n.as_i64().unwrap() as u64)),
        Value::Null => {}
        other => panic!("unexpected {other}"),
    }
}
fn bits(v: &Value) -> Vec<u64> {
    let mut o = Vec::new();
    flat(v, &mut o);
    o
}
fn f32s(v: &Value) -> Vec<f32> {
    bits(v).into_iter().map(|b| f32::from_bits(b as u32)).collect()
}
fn f64s(v: &Value) -> Vec<f64> {
    bits(v).into_iter().map(f64::from_bits).collect()
}
fn f64_1(v: &Value) -> f64 {
    f64::from_bits(v.as_u64().unwrap())
}
fn vec3s(v: &Value) -> Vec<[f32; 3]> {
    f32s(v).chunks(3).map(|c| [c[0], c[1], c[2]]).collect()
}
fn rows_f32(v: &Value) -> Vec<Vec<f32>> {
    v.as_array().unwrap().iter().map(f32s).collect()
}
fn rows_i32(v: &Value) -> Vec<Vec<i32>> {
    v.as_array().unwrap().iter().map(|r| bits(r).into_iter().map(|b| b as i64 as i32).collect()).collect()
}
fn ints(v: &Value) -> Vec<i32> {
    v.as_array().unwrap().iter().map(|x| x.as_i64().unwrap() as i32).collect()
}
fn strings(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect()
}
fn opt_f32(v: &Value) -> Option<Vec<f32>> {
    (!v.is_null()).then(|| f32s(v))
}
fn opt_bool(v: &Value) -> Option<Vec<bool>> {
    v.as_array().map(|a| a.iter().map(|b| b.as_bool().unwrap()).collect())
}

fn assert_f32_rows(label: &str, got: &[Vec<f32>], want: &Value) {
    let g: Vec<u64> = got.iter().flatten().map(|x| u64::from(x.to_bits())).collect();
    let w = bits(want);
    assert_eq!(g.len(), w.len(), "{label}: length");
    if let Some(i) = (0..g.len()).find(|&i| g[i] != w[i]) {
        panic!(
            "{label}: first mismatch at flat index {i}: got {} ({:#x}) want {} ({:#x})",
            f32::from_bits(g[i] as u32), g[i], f32::from_bits(w[i] as u32), w[i]
        );
    }
}
fn assert_i32_rows(label: &str, got: &[Vec<i32>], want: &Value) {
    let g: Vec<i32> = got.iter().flatten().copied().collect();
    let w: Vec<i32> = bits(want).into_iter().map(|b| b as i64 as i32).collect();
    assert_eq!(g, w, "{label}");
}
fn assert_f64(label: &str, got: &[f64], want: &Value) {
    let w = f64s(want);
    assert_eq!(got.len(), w.len(), "{label}: length");
    for (i, (a, b)) in got.iter().zip(&w).enumerate() {
        assert_eq!(a.to_bits(), b.to_bits(), "{label}[{i}]: got {a:e} want {b:e}");
    }
}

fn skin_from(v: &Value) -> SkinData {
    let verts = vec3s(&v["vertices"]);
    let tris: Vec<[u32; 3]> = v["triangles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            let t = t.as_array().unwrap();
            [t[0].as_u64().unwrap() as u32, t[1].as_u64().unwrap() as u32, t[2].as_u64().unwrap() as u32]
        })
        .collect();
    let mut sd = SkinData::from_geometry(verts, tris, 4);
    sd.weights = rows_f32(&v["weights"]);
    sd.bone_indices = rows_i32(&v["bone_indices"]);
    sd.bone_names = strings(&v["bone_names"]);
    sd.segment_ids = ints(&v["segment_ids"]);
    sd
}

fn segs(v: &Value) -> Vec<SegmentInfo> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| SegmentInfo {
            start_index: s["start_index"].as_i64().unwrap(),
            num_primitives: s["num_primitives"].as_i64().unwrap(),
            user_index: s["user_index"].as_i64().unwrap(),
            sub_segments: s["sub"]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| SubSegmentInfo {
                    start_index: x[0].as_i64().unwrap(),
                    num_primitives: x[1].as_i64().unwrap(),
                    user_index: x[2].as_i64().unwrap(),
                    bone_id: x[3].as_u64().unwrap() as u32,
                    cut_offsets: f32s(&x[4]),
                })
                .collect(),
        })
        .collect()
}

#[test]
fn normalize_weights_parity() {
    let g = golden!();
    for (n, c) in g["normalize"].as_array().unwrap().iter().enumerate() {
        let locked: HashSet<i32> = ints(&c["locked"]).into_iter().collect();
        let (w, bi, modified) = normalize_weights(
            &rows_f32(&c["w"]),
            &rows_i32(&c["bi"]),
            c["max_bones"].as_u64().unwrap() as usize,
            &locked,
        );
        assert_f32_rows(&format!("normalize[{n}].w"), &w, &c["out_w"]);
        assert_i32_rows(&format!("normalize[{n}].bi"), &bi, &c["out_bi"]);
        assert_eq!(modified as u64, c["modified"].as_u64().unwrap(), "normalize[{n}] modified");
    }
}

#[test]
fn transfer_weights_parity() {
    let g = golden!();
    let t = &g["transfer"];
    let src = skin_from(&t["source"]);
    let targets = vec3s(&t["targets"]);
    for (n, c) in t["cases"].as_array().unwrap().iter().enumerate() {
        let method = c["method"].as_str().unwrap();
        let (w, bi, st) =
            transfer_weights(&src, &targets, method, f64_1(&c["radius"]), f64_1(&c["threshold"]));
        let label = format!("transfer[{n}] {method}");
        assert_f32_rows(&format!("{label}.w"), &w, &c["out_w"]);
        assert_i32_rows(&format!("{label}.bi"), &bi, &c["out_bi"]);
        let s = &c["stats"];
        assert_eq!(st.method, s["method"].as_str().unwrap());
        assert_eq!(st.transferred as u64, s["transferred"].as_u64().unwrap());
        assert_eq!(st.fallback_count as u64, s["fallback_count"].as_u64().unwrap(), "{label} fallbacks");
        assert_eq!(st.fallback_threshold.map(f64::to_bits), s.get("fallback_threshold").map(|x| x.as_u64().unwrap()));
    }
    let e = &g["transfer_empty"];
    let (w, bi, st) = transfer_weights(&SkinData::empty(4), &targets[..3], "hybrid", 10.0, 0.0);
    assert_f32_rows("empty.w", &w, &e["out_w"]);
    assert_i32_rows("empty.bi", &bi, &e["out_bi"]);
    assert_eq!((st.transferred, st.fallback_count), (0, 0));
}

#[test]
fn partitions_parity() {
    let g = golden!();
    let p = &g["partitions"];
    let mut sd = skin_from(&p["skin"]);
    assert_eq!(parts::assign_partitions_from_bones(&sd), ints(&p["by_bones"]));
    let reference = skin_from(&p["reference"]);
    assert_eq!(parts::assign_partitions_from_reference(&sd, &reference), ints(&p["from_reference"]));

    let ids = ints(&p["body_ids"]);
    let (segments, seg_ids) = parts::rebuild_fo4_segments_from_body_parts(&sd, &ids).unwrap();
    assert_eq!(segments, segs(&p["segments"]));
    assert_eq!(seg_ids, ints(&p["segment_ids"]));

    let mut sync = sd.clone();
    sync.segment_ids = ints(&p["sync_ids"]);
    sync.segments = segs(&serde_json::json!(p["sync_templates"]));
    let synced = parts::sync_fo4_segments_from_ids(&mut sync).unwrap();
    assert_eq!(synced, segs(&p["synced"]));
    assert_eq!(sync.segment_ids, ints(&p["synced_ids"]));

    sd.segment_ids = ints(&p["blocks_in_ids"]);
    for (limit, want) in p["blocks"].as_object().unwrap() {
        let blocks = parts::generate_skin_partition_blocks(&sd, limit.parse().unwrap());
        let want = want.as_array().unwrap();
        assert_eq!(blocks.len(), want.len(), "blocks@{limit}");
        for (b, w) in blocks.iter().zip(want) {
            assert_eq!(i64::from(b.body_part), w["body_part"].as_i64().unwrap());
            assert_eq!(b.bones, ints(&w["bones"]));
            let tris: Vec<u64> = b.triangles.iter().flatten().map(|x| u64::from(*x)).collect();
            assert_eq!(tris, bits(&w["triangles"]));
            let vm: Vec<u64> = b.vertex_map.iter().map(|x| u64::from(*x)).collect();
            assert_eq!(vm, bits(&w["vertex_map"]));
        }
    }
    for pair in p["ssf"].as_array().unwrap() {
        let (input, want) = (pair[0].as_str().unwrap(), pair[1].as_str().unwrap());
        assert_eq!(parts::generate_ssf_path(input), want, "ssf {input}");
    }
}

#[test]
fn brushes_parity() {
    let g = golden!();
    let b = &g["brushes"];
    let positions = vec3s(&b["positions"]);
    let tris: Vec<[u32; 3]> = bits(&b["triangles"]).chunks(3).map(|c| [c[0] as u32, c[1] as u32, c[2] as u32]).collect();
    let (w0, bi0) = (rows_f32(&b["w"]), rows_i32(&b["bi"]));
    let center = vec3s(&b["center"])[0];
    let adj = brushes::build_adjacency(&tris, positions.len());
    let want_adj: Vec<Vec<usize>> = b["adjacency"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| bits(r).into_iter().map(|x| x as usize).collect())
        .collect();
    assert_eq!(adj, want_adj, "adjacency");

    for (n, c) in b["cases"].as_array().unwrap().iter().enumerate() {
        let op = c["op"].as_str().unwrap();
        let label = format!("brush[{n}] {op}");
        let vm = opt_f32(&c["vertex_mask"]);
        let sm = opt_bool(&c["selection_mask"]);
        let brush = |radius_key: &str, strength_key: &str| Brush {
            positions: &positions,
            center,
            radius: f64_1(&c[radius_key]),
            strength: f64_1(&c[strength_key]),
            vertex_mask: vm.as_deref(),
            selection_mask: sm.as_deref(),
        };
        let (w, bi) = match op {
            "paint" => {
                let mode = match c["mode"].as_str().unwrap() {
                    "add" => PaintMode::Add,
                    "subtract" => PaintMode::Subtract,
                    _ => PaintMode::Set,
                };
                brushes::paint_weight(
                    &w0, &bi0, c["bone"].as_i64().unwrap() as i32, &brush("radius", "strength"), mode,
                    f64_1(&c["falloff"]), c["auto_normalize"].as_bool().unwrap(),
                )
            }
            "smooth" => brushes::smooth_weights(
                &w0, &bi0, &adj, &brush("radius", "strength"), c["iterations"].as_u64().unwrap() as usize,
            ),
            "blur" => brushes::blur_weights(&w0, &bi0, &brush("radius", "strength")),
            "gradient" => brushes::gradient_weights(
                &w0, &bi0, c["bone"].as_i64().unwrap() as i32, &positions,
                vec3s(&c["start"])[0], vec3s(&c["end"])[0], c["auto_normalize"].as_bool().unwrap(),
            ),
            "mirror" => {
                let side = match c["side"].as_str().unwrap() {
                    "positive" => MirrorSide::Positive,
                    "negative" => MirrorSide::Negative,
                    _ => MirrorSide::Both,
                };
                brushes::mirror_weights(
                    &rows_f32(&c["in_w"]), &rows_i32(&c["in_bi"]), &strings(&c["names"]),
                    &vec3s(&c["positions"]), c["axis"].as_u64().unwrap() as usize, f64_1(&c["tolerance"]), side,
                )
            }
            "flood" => brushes::flood_fill_weight(
                &w0, &bi0, c["bone"].as_i64().unwrap() as i32, f64_1(&c["value"]),
                c["start"].as_u64().unwrap() as usize, &adj, f64_1(&c["threshold"]), true,
                vm.as_deref(), sm.as_deref(),
            ),
            other => panic!("unknown op {other}"),
        };
        assert_f32_rows(&format!("{label}.w"), &w, &c["out_w"]);
        assert_i32_rows(&format!("{label}.bi"), &bi, &c["out_bi"]);
    }
}

fn q4(v: &Value) -> [f64; 4] {
    let f = f64s(v);
    [f[0], f[1], f[2], f[3]]
}
fn v3(v: &Value) -> [f64; 3] {
    let f = f64s(v);
    [f[0], f[1], f[2]]
}
fn m3_flat(m: &[[f64; 3]; 3]) -> Vec<f64> {
    m.iter().flatten().copied().collect()
}

#[test]
fn quat_util_parity() {
    let g = golden!();
    let q = &g["quat"];
    let quats: Vec<[f64; 4]> = f64s(&q["quats"]).chunks(4).map(|c| [c[0], c[1], c[2], c[3]]).collect();
    let vecs: Vec<[f64; 3]> = f64s(&q["vecs"]).chunks(3).map(|c| [c[0], c[1], c[2]]).collect();
    for (i, a) in quats.iter().enumerate() {
        let p = quats[(i + 3) % quats.len()];
        assert_f64(&format!("mul[{i}]"), &qu::quat_multiply(*a, p), &q["mul"][i]);
        let scaled = [a[0] * 2.5, a[1] * 2.5, a[2] * 2.5, a[3] * 2.5];
        assert_f64(&format!("norm[{i}]"), &qu::quat_normalize(scaled), &q["norm"][i]);
        assert_f64(&format!("conj[{i}]"), &qu::quat_conjugate(*a), &q["conj"][i]);
        let m = qu::quat_to_matrix(*a);
        assert_f64(&format!("mat[{i}]"), &m3_flat(&m), &q["mat"][i]);
        assert_f64(&format!("mat_to_quat[{i}]"), &qu::mat_to_quat(&m), &q["mat_to_quat"][i]);
    }
    for (i, v) in vecs.iter().enumerate() {
        assert_f64(&format!("axis_angle[{i}]"), &qu::quat_from_axis_angle(*v, 0.3 * (i as f64 + 1.0)), &q["axis_angle"][i]);
        assert_f64(&format!("from_to[{i}]"), &qu::quat_from_to(*v, vecs[(i + 5) % vecs.len()]), &q["from_to"][i]);
    }
    for (i, m) in q["flip_mats"].as_array().unwrap().iter().enumerate() {
        let f = f64s(m);
        let mat = [[f[0], f[1], f[2]], [f[3], f[4], f[5]], [f[6], f[7], f[8]]];
        assert_f64(&format!("flip[{i}]"), &qu::mat_to_quat(&mat), &q["flip_quats"][i]);
    }
}

#[test]
fn pose_delta_parity() {
    let g = golden!();
    let p = &g["pose"];
    let mut pd = PoseDelta::default();
    pd.set_rotation("A", [0.1, 0.2, 0.3, 0.9]);
    pd.set_rotation("B", [0.0, 0.0, 0.0, -1.0]);
    pd.set_translation("A", [0.0, 0.0, 1.0]);
    pd.set_translation("C", [1e-7, 0.0, 0.0]);
    pd.set_translation("D", [0.5, 0.25, -0.125]);
    pd.set_rotation("D", [0.0, std::f64::consts::FRAC_1_SQRT_2, 0.0, std::f64::consts::FRAC_1_SQRT_2]);
    pd.clear_bone("D");
    assert_eq!(pd.to_json(), p["json"]);
    assert_eq!(PoseDelta::from_json(&p["json"]).unwrap(), pd);
    let edited: Vec<&str> = pd.edited_bones().into_iter().collect();
    assert_eq!(edited, strings(&p["edited"]).iter().map(String::as_str).collect::<Vec<_>>());
    let (r, t) = pd.get_local_transform("A").unwrap();
    assert_f64("local_A.r", &r, &p["local_A"][0]);
    assert_f64("local_A.t", &t, &p["local_A"][1]);
    assert!(pd.get_local_transform("B").is_none() && p["local_B"].is_null());
    assert!(pd.get_local_transform("Z").is_none() && p["local_Z"].is_null());
    assert_eq!(pd.is_empty(), p["empty"].as_bool().unwrap());
    let mut pd2 = pd.clone();
    pd2.set_translation("A", [0.0, 0.0, 1.0 + 1e-10]);
    assert_eq!(pd.equals(&pd2, 1e-9), p["eq_tiny"].as_bool().unwrap());
    assert_eq!(pd.equals(&PoseDelta::default(), 1e-9), p["eq_other"].as_bool().unwrap());
}

#[test]
fn ik_solver_parity() {
    let g = golden!();
    for (i, c) in g["ik"]["cases"].as_array().unwrap().iter().enumerate() {
        let chain = TwoBoneChain {
            root_world_pos: v3(&c["root"]),
            mid_world_pos: v3(&c["mid"]),
            tip_world_pos: v3(&c["tip"]),
            root_to_mid_length: f64_1(&c["l1"]),
            mid_to_tip_length: f64_1(&c["l2"]),
            root_world_rot: q4(&c["q_root"]),
            mid_world_rot: q4(&c["q_mid"]),
            root_local_child_dir: (!c["rd"].is_null()).then(|| v3(&c["rd"])),
            mid_local_child_dir: (!c["md"].is_null()).then(|| v3(&c["md"])),
        };
        let (r, m) = solve_two_bone_ik(&chain, v3(&c["target"]), v3(&c["pole"]));
        assert_f64(&format!("ik[{i}].root"), &r, &c["out_root"]);
        assert_f64(&format!("ik[{i}].mid"), &m, &c["out_mid"]);
    }
    for (i, c) in g["ik"]["world_delta"].as_array().unwrap().iter().enumerate() {
        let out = world_rot_delta_to_local(q4(&c["new"]), q4(&c["old"]), q4(&c["parent"]));
        assert_f64(&format!("world_delta[{i}]"), &out, &c["out"]);
    }
}

fn category(s: &str) -> BoneCategory {
    match s {
        "limb_segment" => BoneCategory::LimbSegment,
        "ik_tip" => BoneCategory::IkTip,
        "ik_pole" => BoneCategory::IkPole,
        _ => BoneCategory::Mount,
    }
}

#[test]
fn bone_classifier_parity() {
    let g = golden!();
    let c = &g["classifier"];
    let names = strings(&c["names"]);
    let parents = ints(&c["parents"]);
    let cats = |v: &[(String, BoneCategory)]| v.iter().map(|(_, c)| c.as_str().to_string()).collect::<Vec<_>>();
    let chain_map = |m: HashMap<String, nif_core_native::bone_edit::bone_classifier::IkChain>| {
        let mut v: Vec<(String, [String; 3])> =
            m.into_iter().map(|(k, c)| (k, [c.root, c.mid, c.tip])).collect();
        v.sort();
        v
    };
    let want_chains = |v: &Value| {
        let mut o: Vec<(String, [String; 3])> = v
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, x)| {
                let s = strings(x);
                (k.clone(), [s[0].clone(), s[1].clone(), s[2].clone()])
            })
            .collect();
        o.sort();
        o
    };

    let bc = BoneClassifier::new();
    let one: Vec<String> = names.iter().map(|n| bc.classify_one(n).as_str().to_string()).collect();
    assert_eq!(one, strings(&c["classify"]));
    let chains = bc.detect_chains(&names, &parents);
    assert_eq!(cats(&bc.classify_all(&names, Some(&chains))), strings(&c["classify_all"]));
    assert_eq!(cats(&bc.classify_all(&names, None)), strings(&c["classify_all_no_chains"]));
    assert_eq!(bc.hidden_bones(&names).into_iter().collect::<Vec<_>>(), strings(&c["hidden"]));
    assert_eq!(chain_map(chains), want_chains(&c["chains"]));

    let mut bc2 = BoneClassifier::new();
    bc2.set_override("Mystery", BoneCategory::IkTip);
    bc2.set_override("Chest", BoneCategory::Mount);
    bc2.set_override("Root", BoneCategory::IkPole);
    bc2.clear_override("Root");
    let one: Vec<String> = names.iter().map(|n| bc2.classify_one(n).as_str().to_string()).collect();
    assert_eq!(one, strings(&c["classify_override"]));
    assert_eq!(chain_map(bc2.detect_chains(&names, &parents)), want_chains(&c["chains_override"]));
    assert_eq!(category("mount"), BoneCategory::Mount);
}

#[test]
fn skeleton_parity() {
    let g = golden!();
    for key in ["compact", "triplet"] {
        let s = &g["skeleton"][key];
        let sm = SkeletonManager::from_xml(s["xml"].as_str().unwrap()).unwrap();
        assert_eq!(sm.bone_names, strings(&s["names"]));
        assert_eq!(sm.parent_indices, ints(&s["parents"]));
        let flat3 = |v: &Vec<[f64; 3]>| v.iter().flatten().copied().collect::<Vec<_>>();
        assert_f64(&format!("{key}.t"), &flat3(&sm.ref_translations), &s["t"]);
        assert_f64(&format!("{key}.r"), &sm.ref_rotations.iter().flatten().copied().collect::<Vec<_>>(), &s["r"]);
        assert_f64(&format!("{key}.s"), &flat3(&sm.ref_scales), &s["s"]);
        let world = sm.world_transforms();
        assert_f64(&format!("{key}.world_t"), &world.iter().flat_map(|w| w.0).collect::<Vec<_>>(), &s["world_t"]);
        for (i, (_, m)) in world.iter().enumerate() {
            assert_f64(&format!("{key}.world_r[{i}]"), &m3_flat(m), &s["world_r"][i]);
        }
        assert_eq!(sm.get_children("COM"), strings(&s["children_COM"]));
        assert!(sm.get_children("nope").is_empty());
        assert_eq!(sm.get_bone_index("Spine").map(|i| i as u64), s["index_Spine"].as_u64());
        assert!(sm.get_bone_index("nope").is_none() && s["index_nope"].is_null());
    }
}
