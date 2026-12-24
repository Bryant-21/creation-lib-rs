//! Recorded pose goldens (`data/parity/c9a/pose/capture_pose_goldens.py`).
//! Skipped unless `MK_PARITY_DIR` points at the parity tree.

use std::collections::HashMap;
use std::path::PathBuf;

use serde_json::Value;

use super::apply_pose::{apply_pose_to_folder, discover_hkx_files};
use super::pose_writer::{apply_pose_to_animation, build_track_name_map, detect_compression_type};
use super::spline_patcher::{SplinePatcher, TrackKind, decode_quaternion, decode_scalar, encode_quaternion, encode_scalar};
use super::{PoseEdits, direct_int, find_object, int_array, member};
use crate::hkx::types::HkxValue;
use crate::hkx::{HkxFile, HkxMember, HkxObject};

fn goldens() -> Option<Value> {
    let dir = PathBuf::from(std::env::var("MK_PARITY_DIR").ok()?);
    let text = source_vfs::read_to_string(dir.join("c9a/pose/pose_goldens.json")).ok()?;
    serde_json::from_str(&text).ok()
}

fn f64_of(v: &Value) -> f64 {
    f64::from_bits(v.as_u64().unwrap())
}

/// Polar-32 decode goes through sin/cos, which differ from the recording CRT by an ulp or two.
fn assert_bits_close(got: &[u64], want: &[u64], max_ulps: u64, ctx: &str) {
    assert_eq!(got.len(), want.len(), "{ctx}");
    for (g, w) in got.iter().zip(want) {
        assert!(g.abs_diff(*w) <= max_ulps, "{ctx}: {g} vs {w}");
    }
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

fn pose_of(spec: &Value) -> PoseEdits {
    let mut pose = PoseEdits::default();
    for entry in spec["rotations"].as_array().unwrap() {
        pose.rotations.push((entry[0].as_str().unwrap().to_string(), std::array::from_fn(|i| f64_of(&entry[1][i]))));
    }
    for entry in spec["translations"].as_array().unwrap() {
        pose.translations.push((entry[0].as_str().unwrap().to_string(), std::array::from_fn(|i| f64_of(&entry[1][i]))));
    }
    pose
}

fn flatten_f32_bits(v: &HkxValue, out: &mut Vec<u64>) {
    match v {
        HkxValue::F32(x) => out.push(x.to_bits() as u64),
        HkxValue::F32List(l) => out.extend(l.iter().map(|x| x.to_bits() as u64)),
        HkxValue::Array(items) => items.iter().for_each(|i| flatten_f32_bits(i, out)),
        other => panic!("unexpected {other:?}"),
    }
}

fn check_dump(file: &HkxFile, golden: &Value, label: &str) {
    for (class, members) in golden.as_object().unwrap() {
        let obj = find_object(file, class).unwrap_or_else(|| panic!("{label}: no {class}"));
        for (name, entry) in members.as_object().unwrap() {
            let (kind, want) = (entry[0].as_str().unwrap(), &entry[1]);
            let got = member(obj, name).unwrap_or_else(|| panic!("{label}: {class}.{name} missing"));
            let ctx = format!("{label}: {class}.{name}");
            match kind {
                "d" => {
                    if let Some(want) = want.as_i64() {
                        assert_eq!(super::value_int(got), Some(want as i128), "{ctx}");
                    }
                }
                "bytes" => {
                    let bytes: Vec<u8> =
                        int_array(obj, name).unwrap().into_iter().map(|b| (b & 0xFF) as u8).collect();
                    assert_eq!(bytes, hex(want.as_str().unwrap()), "{ctx}");
                }
                "int" => {
                    let want: Vec<i128> = want.as_array().unwrap().iter().map(|x| x.as_i64().unwrap() as i128).collect();
                    assert_eq!(int_array(obj, name).unwrap(), want, "{ctx}");
                }
                "f32" => {
                    let mut bits = Vec::new();
                    flatten_f32_bits(got, &mut bits);
                    let want: Vec<u64> = want.as_array().unwrap().iter().map(|x| x.as_u64().unwrap()).collect();
                    assert_eq!(bits, want, "{ctx}");
                }
                // The golden stores None elements when appending to an empty typed array; only the count is real.
                "none" => {
                    let HkxValue::Array(items) = got else { panic!("{ctx}") };
                    assert_eq!(items.len() as u64, want.as_u64().unwrap(), "{ctx}");
                }
                other => panic!("{ctx}: kind {other}"),
            }
        }
    }
}

#[test]
fn pose_writer_matches_baseline() {
    let Some(g) = goldens() else { return };
    for case in g["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let bytes = source_vfs::read(case["anim"].as_str().unwrap()).unwrap();
        let mut file = HkxFile::read(&bytes).unwrap();
        let names: Vec<String> =
            case["bone_names"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect();

        assert_eq!(detect_compression_type(&file), case["format"].as_str().unwrap(), "{label}");
        let map = build_track_name_map(&file, &names);
        let want_map: HashMap<String, usize> =
            case["track_name_map"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_u64().unwrap() as usize)).collect();
        assert_eq!(map, want_map, "{label}: track map");

        check_dump(&file, &case["before"], &format!("{label} (before)"));
        let result = apply_pose_to_animation(&mut file, &pose_of(&case["pose"]), &names);
        let want = &case["result"];
        assert_eq!(result.success, want["success"].as_bool().unwrap(), "{label}");
        assert_eq!(result.message, want["message"].as_str().unwrap(), "{label}");
        assert_eq!(result.compression_type, want["compression_type"].as_str().unwrap(), "{label}");
        let want_bones: Vec<&str> = want["bones_modified"].as_array().unwrap().iter().map(|b| b.as_str().unwrap()).collect();
        assert_eq!(result.bones_modified, want_bones, "{label}");
        check_dump(&file, &case["after"], &format!("{label} (after)"));
    }
}

#[test]
fn spline_codecs_match_baseline() {
    let Some(g) = goldens() else { return };
    let codec = &g["codec"];
    let quats: Vec<[f64; 4]> = codec["quats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| std::array::from_fn(|i| f64_of(&q[i])))
        .collect();
    for (rq, encoded) in codec["encoded"].as_object().unwrap() {
        let rq: u8 = rq.parse().unwrap();
        let decoded = &codec["decoded"][rq.to_string()];
        for (i, q) in quats.iter().enumerate() {
            let enc = encode_quaternion(*q, rq).unwrap();
            assert_eq!(enc, hex(encoded[i].as_str().unwrap()), "encode rq={rq} #{i}");
            let dec = decode_quaternion(&enc, 0, rq).unwrap();
            let want: [f64; 4] = std::array::from_fn(|k| f64_of(&decoded[i][k]));
            let ulps = 0;
            assert_bits_close(&dec.map(f64::to_bits), &want.map(f64::to_bits), ulps, &format!("decode rq={rq} #{i}"));
        }
    }
    for s in codec["scalars"].as_array().unwrap() {
        let quant = s["quant"].as_u64().unwrap() as u8;
        let (mn, mx, v) = (f64_of(&s["mn"]), f64_of(&s["mx"]), f64_of(&s["v"]));
        let enc = encode_scalar(v, mn, mx, quant);
        assert_eq!(enc, hex(s["enc"].as_str().unwrap()));
        assert_eq!(decode_scalar(&enc, 0, mn, mx, quant).unwrap().to_bits(), s["dec"].as_u64().unwrap());
    }
}

#[test]
fn spline_walker_matches_baseline() {
    let Some(g) = goldens() else { return };
    let case = &g["cases"][0];
    let file = HkxFile::read(&source_vfs::read(case["anim"].as_str().unwrap()).unwrap()).unwrap();
    let patcher = SplinePatcher::from_hkx_file(&file).unwrap();
    let kind = |s: &str| match s {
        "identity" => TrackKind::Identity,
        "static" => TrackKind::Static,
        _ => TrackKind::Spline,
    };
    let tracks = g["codec"]["frog_walkforward_tracks"].as_array().unwrap();
    assert_eq!(tracks.len(), patcher.track_masks.len());
    let mut with_spline_pos = 0;
    for t in tracks {
        let i = t["track"].as_u64().unwrap() as usize;
        let m = patcher.track_masks[i];
        assert_eq!((m.pos_type, m.rot_type, m.scale_type), (kind(t["pos"].as_str().unwrap()), kind(t["rot"].as_str().unwrap()), kind(t["scale"].as_str().unwrap())));
        assert_eq!((m.pos_quant, m.rot_quant, m.scale_quant), (t["pq"].as_u64().unwrap() as u8, t["rq"].as_u64().unwrap() as u8, t["sq"].as_u64().unwrap() as u8));
        let bits = |v: &Value| -> Vec<Vec<u64>> {
            v.as_array().unwrap().iter().map(|c| c.as_array().unwrap().iter().map(|x| x.as_u64().unwrap()).collect()).collect()
        };
        let got_t: Vec<Vec<u64>> = patcher.translation_cps(i, 0).unwrap().iter().map(|c| c.map(f64::to_bits).to_vec()).collect();
        assert_eq!(got_t, bits(&t["tcps"]), "translation cps track {i}");
        let got_r: Vec<Vec<u64>> = patcher.rotation_cps(i, 0).unwrap().iter().map(|c| c.map(f64::to_bits).to_vec()).collect();
        let ulps = 0;
        let want_r = bits(&t["rcps"]);
        assert_eq!(got_r.len(), want_r.len(), "rotation cp count track {i}");
        for (g, w) in got_r.iter().zip(&want_r) {
            assert_bits_close(g, w, ulps, &format!("rotation cps track {i}"));
        }
        let single: Vec<u64> = patcher.single_rotation(i, 0).unwrap().map(f64::to_bits).to_vec();
        let want_single: Vec<u64> = t["single_rot"].as_array().unwrap().iter().map(|x| x.as_u64().unwrap()).collect();
        assert_bits_close(&single, &want_single, ulps, &format!("single rotation track {i}"));
        with_spline_pos += usize::from(m.pos_type == TrackKind::Spline);
    }
    assert!(with_spline_pos > 0, "fixture should exercise spline position tracks");
}

#[test]
fn apply_pose_to_folder_writes_reloadable_files() {
    let Some(g) = goldens() else { return };
    let case = &g["cases"][0];
    let tmp = std::env::temp_dir().join(format!("c9a3_apply_pose_{}", std::process::id()));
    let (input, output) = (tmp.join("in"), tmp.join("out"));
    std::fs::create_dir_all(input.join("sub")).unwrap();
    source_vfs::copy(case["anim"].as_str().unwrap(), input.join("sub/Walk.HKX")).unwrap();
    std::fs::write(input.join("notes.txt"), b"x").unwrap();
    let names: Vec<String> = case["bone_names"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect();
    let pose = pose_of(&case["pose"]);

    assert!(discover_hkx_files(&input, false).is_empty());
    assert_eq!(discover_hkx_files(&input, true).len(), 1);

    let mut seen = Vec::new();
    let mut cb = |i: usize, n: usize, name: &str| seen.push((i, n, name.to_string()));
    let dry = apply_pose_to_folder(&pose, &names, &input, &output, true, Some(&mut cb), true);
    assert!(dry[0].dry_run && !output.exists());
    assert_eq!(seen, vec![(1, 1, "sub/Walk.HKX".to_string())]);

    let results = apply_pose_to_folder(&pose, &names, &input, &output, false, None, true);
    assert!(results[0].success, "{}", results[0].message);
    let reloaded = HkxFile::read(&source_vfs::read(output.join("sub/Walk.HKX")).unwrap()).unwrap();
    check_dump(&reloaded, &case["after"], "reloaded");
    std::fs::remove_dir_all(&tmp).unwrap();
}

fn interleaved_file(num_tracks: i32, rows: Vec<Vec<f32>>) -> HkxFile {
    let member = |name: &str, value| HkxMember { name: name.into(), value };
    let anim = HkxObject {
        name: None,
        offset: 0,
        signature: 0,
        class_name: "hkaInterleavedUncompressedAnimation".into(),
        members: vec![
            member("numberOfTransformTracks", HkxValue::I32(num_tracks)),
            member("transforms", HkxValue::Array(rows.into_iter().map(HkxValue::F32List).collect())),
        ],
    };
    let binding = HkxObject {
        name: None,
        offset: 0,
        signature: 0,
        class_name: "hkaAnimationBinding".into(),
        members: vec![member("transformTrackToBoneIndices", HkxValue::Array(vec![HkxValue::I16(0)]))],
    };
    HkxFile::from_tagxml(0, "hk_2014.1.0-r1", vec![anim, binding])
}

#[test]
fn interleaved_applies_delta_and_adds_identity_tracks() {
    let ident = |p: f32| vec![p, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0];
    let mut file = interleaved_file(1, vec![ident(1.0), ident(2.0)]);
    let names = vec!["A".to_string(), "B".to_string()];
    let h = std::f64::consts::FRAC_1_SQRT_2;
    let pose = PoseEdits {
        rotations: vec![("B".into(), [0.0, 0.0, h, h])],
        translations: vec![("A".into(), [10.0, 0.5, 0.0])],
    };
    let r = apply_pose_to_animation(&mut file, &pose, &names);
    assert!(r.success, "{}", r.message);
    assert_eq!(r.bones_modified, ["A", "B"]);

    let anim = find_object(&file, "hkaInterleavedUncompressedAnimation").unwrap();
    assert_eq!(direct_int(anim, "numberOfTransformTracks", 0), 2);
    let HkxValue::Array(rows) = member(anim, "transforms").unwrap() else { panic!() };
    assert_eq!(rows.len(), 4, "frame-major: 2 frames x 2 tracks");
    let row = |i: usize| match &rows[i] {
        HkxValue::F32List(l) => l.clone(),
        _ => panic!(),
    };
    assert_eq!(&row(0)[..3], &[11.0, 0.5, 0.0]);
    assert_eq!(&row(2)[..3], &[12.0, 0.5, 0.0]);
    assert_eq!(&row(1)[..8], &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, h as f32, h as f32]);
    assert_eq!(&row(3)[4..8], &row(1)[4..8]);
    let binding = find_object(&file, "hkaAnimationBinding").unwrap();
    assert_eq!(int_array(binding, "transformTrackToBoneIndices").unwrap(), [0, 1]);
}
