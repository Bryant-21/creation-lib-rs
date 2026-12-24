//! Golden parity. Runs only when `MK_PARITY_DIR` points at the parity data root
//! (it must contain `c3/corpus.txt` and the `c3/*.golden.json` files).

use std::fs;
use std::path::PathBuf;

use materials_native::cdb_view::MaterialsCdb;
use materials_native::mass_edit::{self, JsonObject, MaterialType};
use materials_native::{bgem, bgsm, ce2};
use serde_json::Value;

#[derive(serde::Deserialize)]
struct Ordered {
    json_src: JsonObject,
    bgem_json_in: JsonObject,
    bgem_json_out: JsonObject,
    selected_json_out: JsonObject,
}

fn parity_dir() -> Option<PathBuf> {
    std::env::var_os("MK_PARITY_DIR").map(|d| PathBuf::from(d).join("c3"))
}

fn golden(dir: &std::path::Path, name: &str) -> Value {
    serde_json::from_str(&fs::read_to_string(dir.join(name)).unwrap()).unwrap()
}

#[test]
fn corpus_parse_write_is_byte_equal() {
    let Some(dir) = parity_dir() else { return };
    let corpus = fs::read_to_string(dir.join("corpus.txt")).unwrap();
    let mut checked = 0;
    let mut failures = Vec::new();
    for path in corpus.lines().filter(|l| !l.trim().is_empty()) {
        let bytes = fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let rewritten = if path.to_lowercase().ends_with(".bgsm") {
            bgsm::parse(&bytes).map(|m| bgsm::write(&m))
        } else {
            bgem::parse(&bytes).map(|m| bgem::write(&m))
        };
        match rewritten {
            Ok(out) if out == bytes => {}
            Ok(out) => failures.push(format!("{path}: bytes differ (in {} out {})", bytes.len(), out.len())),
            Err(e) => failures.push(format!("{path}: parse failed: {e}")),
        }
        checked += 1;
    }
    println!("corpus checked={checked} failures={}", failures.len());
    for f in failures.iter().take(20) {
        println!("  {f}");
    }
    assert!(checked >= 2000, "corpus too small: {checked}");
    assert!(failures.is_empty(), "{} files do not round-trip", failures.len());
}

fn sha256_hex(bytes: &[u8]) -> String {
    // tiny local SHA-256 to avoid a dependency for one test
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut msg = bytes.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend(((bytes.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

#[test]
fn mass_edit_matches_baseline_golden() {
    let Some(dir) = parity_dir() else { return };
    let g = golden(&dir, "mass_edit.golden.json");
    let work = tempfile::tempdir().unwrap();
    let input = work.path().join("in");
    fs::create_dir_all(&input).unwrap();
    let inputs = g["inputs"].as_array().unwrap();
    let names = g["input_names"].as_array().unwrap();
    for (src, name) in inputs.iter().zip(names) {
        fs::copy(src.as_str().unwrap(), input.join(name.as_str().unwrap())).unwrap();
    }
    let ordered: Ordered = serde_json::from_str(&fs::read_to_string(dir.join("mass_edit.golden.json")).unwrap()).unwrap();
    let json_src = ordered.json_src;
    mass_edit::save_json(&input.join("mat.json"), &json_src).unwrap();
    let folders: Vec<String> = g["folders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap().to_owned())
        .collect();

    let summary = mass_edit::run(&input, &folders, None, true, true, &mut |_| {});
    // run() fails the JSON file on a broken in-function import (errors=1, json=0).
    let o = &g["summary"];
    assert_eq!(summary.scanned as u64, o["scanned"].as_u64().unwrap());
    assert_eq!(summary.processed_bgsm_binary as u64, o["processed_bgsm_binary"].as_u64().unwrap());
    assert_eq!(summary.processed_bgem_binary as u64, o["processed_bgem_binary"].as_u64().unwrap());
    assert_eq!((summary.processed_json_bgsm, summary.errors), (1, 0));
    assert_eq!(o["errors"].as_u64().unwrap(), 1);

    for (rel, want) in g["output_sha256"].as_object().unwrap() {
        let got = sha256_hex(&fs::read(input.join(rel)).unwrap());
        assert_eq!(&got, want.as_str().unwrap(), "{rel}");
    }
    for (rel, want) in g["json_out"].as_object().unwrap() {
        assert_eq!(&fs::read_to_string(input.join(rel)).unwrap(), want.as_str().unwrap(), "{rel}");
    }

    let bgem_in = ordered.bgem_json_in;
    let updated = mass_edit::update_textures_json(&bgem_in, MaterialType::Bgem, "fx", &Default::default());
    let want = ordered.bgem_json_out;
    assert_eq!(updated, want);
    let selected = mass_edit::update_textures_json(
        &json_src,
        MaterialType::Bgsm,
        "fx",
        &["NormalTexture".to_owned()].into_iter().collect(),
    );
    let want = ordered.selected_json_out;
    assert_eq!(selected, want);

    let ov = work.path().join("ov.bgsm");
    fs::copy(input.join(g["override_first_bgsm"].as_str().unwrap()), &ov).unwrap();
    mass_edit::apply_field_override(&ov, "bTree", Value::Bool(true)).unwrap();
    mass_edit::apply_field_override(&ov, "Smoothness", serde_json::json!(0.25)).unwrap();
    assert_eq!(sha256_hex(&fs::read(&ov).unwrap()), g["override_sha256"].as_str().unwrap());
    let err = mass_edit::apply_field_override(&ov, "Nope", Value::from(1)).unwrap_err();
    assert!(err.to_string().contains(g["override_err"].as_str().unwrap()), "{err}");
}

fn json_close(a: &Value, b: &Value, path: &str) {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            let (x, y) = (x.as_f64().unwrap(), y.as_f64().unwrap());
            assert!((x - y).abs() <= 1e-6 * (1.0 + x.abs()), "{path}: {x} vs {y}");
        }
        (Value::Array(x), Value::Array(y)) => {
            assert_eq!(x.len(), y.len(), "{path}: length");
            for (i, (p, q)) in x.iter().zip(y).enumerate() {
                json_close(p, q, &format!("{path}[{i}]"));
            }
        }
        (Value::Object(x), Value::Object(y)) => {
            assert_eq!(x.keys().collect::<Vec<_>>(), y.keys().collect::<Vec<_>>(), "{path}: keys");
            for (k, v) in x {
                json_close(v, &y[k], &format!("{path}.{k}"));
            }
        }
        _ => assert_eq!(a, b, "{path}"),
    }
}

#[test]
fn materials_cdb_matches_baseline_golden() {
    let Some(dir) = parity_dir() else { return };
    let g = golden(&dir, "materials_cdb.golden.json");
    for (s, want) in g["crc"].as_object().unwrap() {
        assert_eq!(materials_native::cdb::bethesda_crc32(s.as_bytes()) as u64, want.as_u64().unwrap(), "{s:?}");
    }
    for (p, want) in g["rid"].as_object().unwrap() {
        let r = materials_native::cdb::resource_id_from_path(p);
        assert_eq!(
            (r.dir as u64, r.file as u64, r.ext as u64),
            (want["dir"].as_u64().unwrap(), want["file"].as_u64().unwrap(), want["ext"].as_u64().unwrap()),
            "{p}"
        );
    }
    let cdb = MaterialsCdb::from_file(g["cdb"].as_str().unwrap()).unwrap();
    let p = cdb.payload();
    assert_eq!(p.class_defs.len() as u64, g["class_defs"].as_u64().unwrap());
    assert_eq!(p.objects.len() as u64, g["objects"].as_u64().unwrap());
    assert_eq!(p.component_info.len() as u64, g["component_info"].as_u64().unwrap());
    assert_eq!(
        p.objects.iter().filter(|o| o.parent_db_id.is_some_and(|d| p.objects.iter().any(|x| x.db_id == d))).count() as u64,
        g["with_parent"].as_u64().unwrap()
    );
    let mut projected = 0;
    for (id, want) in g["reasons"].as_object().unwrap() {
        let id: u32 = id.parse().unwrap();
        let got = cdb.unsupported_projection_reason(id);
        assert_eq!(got.as_deref(), want.as_str(), "reason for {id}");
    }
    for (id, want) in g["projections"].as_object().unwrap() {
        let got = ce2::project(p, id.parse().unwrap()).map(|m| serde_json::to_value(m).unwrap());
        json_close(&got.unwrap_or(Value::Null), want, id);
        projected += 1;
    }
    println!("cdb reasons={} projections={projected}", g["reasons"].as_object().unwrap().len());
}
