//! Goldens from `c9c/capture_fbx_goldens.py` (`MK_PARITY_DIR/c9c/goldens_math.json`). The capture environment has
//! no Autodesk FBX SDK, so only the SDK-free math (weld map, NIF->FBX Euler) can be captured.

use fbx_native::{build_weld_map, rotation_matrix_to_euler};
use serde_json::Value;

fn goldens() -> Option<Value> {
    let path = std::path::PathBuf::from(std::env::var_os("MK_PARITY_DIR")?).join("c9c/goldens_math.json");
    Some(serde_json::from_slice(&std::fs::read(path).ok()?).expect("goldens json"))
}

fn f(v: &Value) -> f64 {
    v.as_f64().unwrap()
}

#[test]
fn euler_matches_baseline() {
    let Some(g) = goldens() else { return eprintln!("MK_PARITY_DIR not set; skipping") };
    for case in g["euler"].as_array().unwrap() {
        let m: [[f64; 3]; 3] = std::array::from_fn(|r| std::array::from_fn(|c| f(&case["matrix"][r][c])));
        let got = rotation_matrix_to_euler(&m);
        for i in 0..3 {
            assert!((got[i] - f(&case["euler"][i])).abs() < 1e-9, "{m:?}: {got:?} vs {}", case["euler"]);
        }
    }
}

#[test]
fn weld_matches_baseline() {
    let Some(g) = goldens() else { return eprintln!("MK_PARITY_DIR not set; skipping") };
    let w = &g["weld"];
    let verts: Vec<[f32; 3]> = w["vertices"].as_array().unwrap().iter().map(|v| std::array::from_fn(|i| f(&v[i]) as f32)).collect();
    let (map, positions) = build_weld_map(&verts);
    let want_map: Vec<usize> = w["orig_to_welded"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as usize).collect();
    assert_eq!(map, want_map);
    assert_eq!(positions.len(), w["welded_positions"].as_array().unwrap().len());
}
