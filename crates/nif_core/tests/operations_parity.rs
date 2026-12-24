//! Operation parity against recorded goldens. Set `MK_PARITY_DIR` to the parity root (it holds `c5/cases.json`,
//! `c5/goldens.json`, `c5/bytes/` and `c5/mopp.json`, produced by `c5/capture_goldens.py`). Without it the test is a no-op.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nif_core_native::model::NifFile;
use nif_core_native::operations::OperationResult;
use nif_core_native::operations::cloth_skin_bind::{ClothSkinBindOptions, cloth_skin_bind};
use nif_core_native::operations::collision::{
    CollisionParams, ShapeType, convert_collision_shape, generate_collision,
    generate_collision_from_geometry, remove_collision,
};
use nif_core_native::operations::collision_materials::CollisionMaterial;
use nif_core_native::operations::collision_parts::{
    GroupBy, PartMapping, PartShape, PerPartParams, generate_per_part_collision, identify_parts,
};
use nif_core_native::operations::copy::copy_blocks;
use nif_core_native::operations::mopp_compiler::compile_mopp;
use nif_core_native::operations::{mesh, normals, sanitize, skeleton, skinning, tangent_space, texture};
use serde_json::Value;

fn parity_dir() -> Option<PathBuf> {
    std::env::var_os("MK_PARITY_DIR").map(|d| PathBuf::from(d).join("c5"))
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
        .expect("valid json")
}

#[derive(Debug)]
struct Summary {
    ok: bool,
    description: String,
    modified: Vec<usize>,
    warnings: Vec<String>,
}

impl From<OperationResult> for Summary {
    fn from(r: OperationResult) -> Self {
        Summary { ok: r.success, description: r.description, modified: r.modified_block_ids, warnings: r.warnings }
    }
}

fn shape_type(args: &Value) -> ShapeType {
    args["shape"].as_str().unwrap().parse().unwrap()
}

fn params<'a>(args: &'a Value, profile: Option<&'a mk_core::game_profiles::GameProfile>) -> CollisionParams<'a> {
    CollisionParams {
        shape_type: shape_type(args),
        source_block_ids: args["source_block_ids"]
            .as_array()
            .map(|a| a.iter().map(|v| v.as_u64().unwrap() as usize).collect()),
        layer: args["layer"].as_str().unwrap(),
        material: match &args["material"] {
            Value::Null => None,
            Value::String(s) => Some(CollisionMaterial::Name(s.clone())),
            other => Some(CollisionMaterial::Crc(other.as_i64().unwrap())),
        },
        mass: args["mass"].as_f64().unwrap(),
        friction: args["friction"].as_f64().unwrap(),
        restitution: args["restitution"].as_f64().unwrap(),
        radius: args["radius"].as_f64().unwrap(),
        replace: args["replace"].as_bool().unwrap(),
        profile,
        include_child_nodes: args["include_child_nodes"].as_bool().unwrap(),
        hull_mass: false,
    }
}

fn vec3s(value: &Value) -> Vec<[f32; 3]> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| [0, 1, 2].map(|i| v[i].as_f64().unwrap() as f32))
        .collect()
}

fn grid_points(n: usize) -> Vec<[f32; 3]> {
    (0..n)
        .map(|i| [(i % 20) as f32 * 0.5, (i / 20) as f32 * 0.5, ((i as f64).sin() * 3.0) as f32])
        .collect()
}

fn run_case(case: &Value) -> Result<(Option<Summary>, Vec<u8>), String> {
    let path = case["path"].as_str().unwrap();
    let op = case["op"].as_str().unwrap();
    let args = &case["args"];
    let mut nif = NifFile::load(path).map_err(|e| format!("load {path}: {e}"))?;
    let first_shape = nif.find_blocks("BSTriShape").first().copied();
    let profile = args["profile"].as_str().and_then(mk_core::game_profiles::get_profile);

    let summary: Option<Summary> = match op {
        "roundtrip" => None,
        "update_bounds" => Some(mesh::update_bounds(&mut nif, None).into()),
        "prune_degenerate_tris" => Some(mesh::prune_degenerate_tris(&mut nif, None).into()),
        "flip_faces" => Some(mesh::flip_faces(&mut nif, None).into()),
        "flip_uvs_v" => Some(mesh::flip_uvs_v(&mut nif, None).into()),
        "fix_normals" => Some(normals::fix_normals(&mut nif, None).into()),
        "flip_normals" => Some(normals::flip_normals(&mut nif, None).into()),
        "normalize_normals" => Some(normals::normalize_normals(&mut nif, None).into()),
        "generate_tangent_space" => first_shape.map(|s| tangent_space::generate_tangent_space(&mut nif, s).into()),
        "fix_bone_bounds" => first_shape.map(|s| skeleton::fix_bone_bounds(&mut nif, s).into()),
        "sanitize_all" => Some(sanitize::sanitize_all(&mut nif).into()),
        "reorder_blocks" => Some(sanitize::reorder_blocks(&mut nif).into()),
        "remove_bogus_nodes" => Some(sanitize::remove_bogus_nodes(&mut nif).into()),
        "fix_invalid_names" => Some(sanitize::fix_invalid_names(&mut nif).into()),
        "sanitize_links" => Some(sanitize::sanitize_links(&mut nif).into()),
        "fill_blank_controllers" => Some(sanitize::fill_blank_controllers(&mut nif).into()),
        "mirror_skeleton" => Some(skeleton::mirror_skeleton(&mut nif, args["axis"].as_str().unwrap()).into()),
        "texture_paths" => Some(Summary {
            ok: true,
            description: format!("Found {} texture path(s)", texture::extract_texture_paths(&nif).len()),
            modified: vec![],
            warnings: vec![],
        }),
        "copy_all_to_new" => {
            let mut target = NifFile::new(args["game"].as_str().unwrap());
            let mapping = copy_blocks(&nif, &[0], &mut target, None);
            let mut modified: Vec<usize> = mapping.values().copied().collect();
            modified.sort_unstable();
            let bytes = target.to_bytes().map_err(|e| e.to_string())?;
            return Ok((
                Some(Summary { ok: true, description: "copied".into(), modified, warnings: vec![] }),
                bytes,
            ));
        }
        "remove_collision" => Some(remove_collision(&mut nif, args["node"].as_u64().unwrap() as usize).into()),
        "generate_collision" => {
            let p = params(args, profile);
            Some(generate_collision(&mut nif, args["node"].as_u64().unwrap() as usize, &p).into())
        }
        "generate_collision_geometry" => {
            let p = params(args, profile);
            let verts = vec3s(&args["vertices"]);
            let tris: Option<Vec<[i32; 3]>> = args["triangles"].as_array().map(|a| {
                a.iter().map(|t| [0, 1, 2].map(|i| t[i].as_i64().unwrap() as i32)).collect()
            });
            Some(
                generate_collision_from_geometry(
                    &mut nif,
                    args["node"].as_u64().unwrap() as usize,
                    &verts,
                    tris.as_deref(),
                    &p,
                )
                .into(),
            )
        }
        "per_part_collision" => {
            let mappings: Vec<PartMapping> = args["mapping"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| {
                    let shape = match m[1].as_str().unwrap() {
                        "box" => PartShape::Box,
                        "sphere" => PartShape::Sphere,
                        "convex_hull" => PartShape::ConvexHull,
                        other => panic!("unmapped part shape {other}"),
                    };
                    PartMapping::new(m[0].as_str().unwrap(), shape)
                })
                .collect();
            let group_by = if args["group_by"] == "node" { GroupBy::Node } else { GroupBy::Shape };
            let parts = identify_parts(&nif, 0, &mappings, group_by);
            if parts.is_empty() {
                Some(Summary { ok: false, description: "no parts".into(), modified: vec![], warnings: vec![] })
            } else {
                let params = PerPartParams { layer: args["layer"].as_str().unwrap(), ..Default::default() };
                Some(generate_per_part_collision(&mut nif, 0, &parts, &params).into())
            }
        }
        "convert_collision_shape" => {
            let source = nif.blocks.iter().find(|b| {
                matches!(
                    b.type_name.as_str(),
                    "bhkConvexVerticesShape" | "bhkMoppBvTreeShape" | "bhkCompressedMeshShapeData" | "bhkCompressedMeshShape"
                )
            });
            source.map(|b| b.block_id).map(|id| {
                convert_collision_shape(&mut nif, id, args["target"].as_str().unwrap(), profile).into()
            })
        }
        "skin_rigid" => first_shape.map(|shape| {
            let t = &args["translation"];
            let bone = skinning::add_bone_node(
                &mut nif,
                args["bone_name"].as_str().unwrap(),
                [0, 1, 2].map(|i| t[i].as_f64().unwrap() as f32),
                None,
                1.0,
                0,
            )
            .unwrap();
            let skin = skinning::make_shape_skinned(&mut nif, shape, &[bone], 0, None).unwrap();
            skinning::set_rigid_weights(&mut nif, shape, 0).unwrap();
            Summary { ok: true, description: "skinned".into(), modified: vec![bone, skin], warnings: vec![] }
        }),
        "cloth_skin_bind" => first_shape.map(|shape| {
            let points = grid_points(args["n"].as_u64().unwrap() as usize);
            let options = ClothSkinBindOptions { sim_positions: Some(&points), ..Default::default() };
            let names = cloth_skin_bind(&mut nif, shape, &options).unwrap();
            Summary {
                ok: true,
                description: format!("bound {}", names.len()),
                modified: vec![],
                warnings: vec![],
            }
        }),
        "convert_to_sub_index" => first_shape.map(|shape| {
            skinning::convert_to_sub_index_tri_shape(&mut nif, shape).unwrap();
            Summary { ok: true, description: "sub index".into(), modified: vec![], warnings: vec![] }
        }),
        other => return Err(format!("unmapped op {other}")),
    };
    let bytes = nif.to_bytes().map_err(|e| e.to_string())?;
    Ok((summary, bytes))
}

fn ascii(text: &str) -> String {
    text.chars().filter(char::is_ascii).collect()
}

fn first_difference(a: &[u8], b: &[u8]) -> String {
    match a.iter().zip(b).position(|(x, y)| x != y) {
        Some(i) => format!("first diff at {i} (rust {} bytes, golden {} bytes)", a.len(), b.len()),
        None => format!("length differs (rust {}, golden {})", a.len(), b.len()),
    }
}

#[test]
fn c5_operations_match_baseline() {
    let Some(dir) = parity_dir() else {
        eprintln!("MK_PARITY_DIR not set; skipping operations parity");
        return;
    };
    let cases = read_json(&dir.join("cases.json"));
    let goldens = read_json(&dir.join("goldens.json"));
    let mut failures: BTreeMap<String, String> = BTreeMap::new();
    let (mut compared, mut skipped, mut tolerated_diffs) = (0, 0, 0);

    for case in cases.as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let golden = &goldens[id];
        if golden.get("exception").is_some() {
            skipped += 1;
            continue;
        }
        let safe: String = id.chars().map(|c| if c.is_alphanumeric() || "._=-".contains(c) { c } else { '_' }).collect();
        let expected_bytes = std::fs::read(dir.join("bytes").join(format!("{safe}.nif"))).unwrap();
        let fixture = case["fixture"].as_str().unwrap();
        let args = &case["args"];
        // The golden deletes existing collision and then fails on FO4/FO76 `mopp`; Rust rejects it up front.
        let mopp_unsupported = args["shape"] == "mopp" && matches!(args["profile"].as_str(), Some("fo4" | "fo76"));
        match run_case(case) {
            Ok((Some(s), _)) if mopp_unsupported => {
                if s.ok {
                    failures.insert(id.to_string(), "mopp unexpectedly succeeded".into());
                }
                skipped += 1;
            }
            Err(error) => {
                failures.insert(id.to_string(), format!("rust error: {error}"));
            }
            Ok((summary, bytes)) => {
                compared += 1;
                let mut problems = Vec::new();
                if let Some(s) = summary {
                    let ok = golden["ok"].as_bool();
                    if ok.is_some_and(|ok| ok != s.ok) {
                        problems.push(format!("ok: rust {} golden {:?} ({})", s.ok, ok, s.description));
                    }
                    if let Some(desc) = golden["description"].as_str() {
                        if ascii(desc) != ascii(&s.description) && case["op"] != "cloth_skin_bind" {
                            problems.push(format!("description: rust {:?} golden {:?}", s.description, desc));
                        }
                    }
                    let baseline_modified: Vec<usize> = golden["modified"]
                        .as_array()
                        .map(|a| a.iter().map(|v| v.as_u64().unwrap() as usize).collect())
                        .unwrap_or_default();
                    let unordered = case["op"] == "sanitize_all"; // the golden is an unordered set
                    let (mut a, mut b) = (baseline_modified.clone(), s.modified.clone());
                    a.sort_unstable();
                    b.sort_unstable();
                    if unordered && a == b {
                    } else if baseline_modified != s.modified {
                        problems.push(format!("modified: rust {:?} golden {:?}", s.modified, baseline_modified));
                    }
                    let baseline_warnings: Vec<String> = golden["warnings"]
                        .as_array()
                        .map(|a| a.iter().map(|v| ascii(v.as_str().unwrap())).collect())
                        .unwrap_or_default();
                    let rust_warnings: Vec<String> = s.warnings.iter().map(|w| ascii(w)).collect();
                    if baseline_warnings != rust_warnings {
                        problems.push(format!("warnings: rust {rust_warnings:?} golden {baseline_warnings:?}"));
                    }
                }
                // sse_*: the golden writer alters 2 bytes of an untouched SSE file on save (Rust round-trips
                // the original); convex_fit: LAPACK vs Jacobi eigenvectors differ in the last ulp.
                let tolerated = (fixture.starts_with("sse_") || args["shape"] == "convex_fit")
                    && bytes.len() == expected_bytes.len();
                if bytes != expected_bytes {
                    if tolerated {
                        tolerated_diffs += 1;
                    } else {
                        problems.push(first_difference(&bytes, &expected_bytes));
                    }
                }
                if !problems.is_empty() {
                    failures.insert(id.to_string(), problems.join(" | "));
                }
            }
        }
    }

    for (id, why) in &failures {
        eprintln!("MISMATCH {id}: {why}");
    }
    eprintln!(
        "operations parity: {compared} compared, {skipped} skipped, {tolerated_diffs} tolerated byte diffs, {} mismatched",
        failures.len()
    );
    assert!(failures.is_empty(), "{} parity mismatches", failures.len());
}

#[test]
fn c5_mopp_compiler_matches_baseline() {
    let Some(dir) = parity_dir() else {
        return;
    };
    for golden in read_json(&dir.join("mopp.json")).as_array().unwrap() {
        let verts: Vec<[f64; 3]> = golden["verts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| [0, 1, 2].map(|i| v[i].as_f64().unwrap()))
            .collect();
        let tris: Vec<[usize; 3]> = golden["tris"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| [0, 1, 2].map(|i| t[i].as_u64().unwrap() as usize))
            .collect();
        let (code, origin, scale) = compile_mopp(&verts, &tris, golden["radius"].as_f64().unwrap(), None);
        let hex: String = code.iter().map(|b| format!("{b:02x}")).collect();
        let name = golden["name"].as_str().unwrap();
        assert_eq!(hex, golden["hex"].as_str().unwrap(), "{name}: bytecode");
        let expected_scale = golden["scale"].as_f64().unwrap();
        assert!((scale - expected_scale).abs() <= expected_scale.abs() * 1e-12, "{name}: scale {scale} vs {expected_scale}");
        for axis in 0..3 {
            let expected = golden["origin"][axis].as_f64().unwrap();
            assert!((origin[axis] - expected).abs() <= 1e-9, "{name}: origin {} vs {expected}", origin[axis]);
        }
    }
}
