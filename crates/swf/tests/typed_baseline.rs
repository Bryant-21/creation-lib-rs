//! Parity of the typed SWF layer against recorded output.
//!
//! Gated on `MK_PARITY_DIR` (the repo's `data/parity`). Corpus paths in `c4/swf_corpus.txt` are relative to the
//! repo root, two levels above it. Goldens hold parse, `write_swf` and `shape_to_svg` output.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};
use swf_native::container::decompress;
use swf_native::parser::parse_swf;
use swf_native::svg_io::{DEFAULT_BACKGROUND, DEFAULT_SCALE, shape_to_svg};
use swf_native::writer::{write_swf, write_swf_preserving};

fn parity_dir() -> Option<PathBuf> {
    std::env::var_os("MK_PARITY_DIR").map(PathBuf::from)
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn body(data: &[u8]) -> Vec<u8> {
    decompress(data).unwrap().body
}

#[test]
fn parse_write_and_svg_match_baseline() {
    let Some(parity) = parity_dir() else {
        eprintln!("MK_PARITY_DIR not set; skipping");
        return;
    };
    let c4 = parity.join("c4");
    let root = parity.join("..").join("..");
    let corpus = std::fs::read_to_string(c4.join("swf_corpus.txt")).unwrap();
    let golden: BTreeMap<String, Value> =
        serde_json::from_slice(&std::fs::read(c4.join("swf_parse_write.golden.json")).unwrap()).unwrap();

    let (mut files, mut preserved, mut svgs, mut svg_baseline_errors) = (0, 0, 0, 0);
    let mut failures: Vec<String> = Vec::new();
    for line in corpus.lines().filter(|l| !l.is_empty()) {
        let want = &golden[line];
        let data = std::fs::read(root.join(line)).unwrap();
        files += 1;
        let doc = match parse_swf(&data) {
            Ok(doc) => doc,
            Err(e) => {
                if want.get("error").is_none() {
                    failures.push(format!("{line}: parse failed: {e}"));
                }
                continue;
            }
        };
        if let Some(err) = want.get("error") {
            failures.push(format!("{line}: baseline failed ({err}) but Rust parsed"));
            continue;
        }

        let written = write_swf(&doc, None).unwrap();
        let got_body = body(&written);
        if sha(&got_body) != want["written_body_sha256"] || got_body.len() as u64 != want["written_body_len"] {
            failures.push(format!("{line}: re-encoded body differs from baseline"));
        }
        if doc.tags.len() as u64 != want["tags"]
            || doc.main_timeline.frames.len() as u64 != want["frames"]
            || doc.symbols.len() as u64 != want["symbols"]
        {
            failures.push(format!("{line}: tag/frame/symbol counts differ"));
        }

        if body(&write_swf_preserving(&doc, None).unwrap()) == body(&data) {
            preserved += 1;
        } else {
            failures.push(format!("{line}: preserving write is not byte-equal to the original body"));
        }

        let want_svgs = want["svg_sha256"].as_object().unwrap();
        if want_svgs.len() != doc.shapes.len() {
            failures.push(format!("{line}: shape count differs"));
        }
        for (id, shape) in &doc.shapes {
            let expected = want_svgs[&id.to_string()].as_str().unwrap();
            if expected.starts_with("ERR:") {
                svg_baseline_errors += 1;
                continue;
            }
            let svg = shape_to_svg(shape, DEFAULT_SCALE, Some(DEFAULT_BACKGROUND));
            svgs += 1;
            if sha(svg.as_bytes()) != expected {
                failures.push(format!("{line}: svg of shape {id} differs"));
            }
        }
    }
    eprintln!(
        "c4 parity: files={files} preserved_byte_equal={preserved} svgs_equal={svgs} baseline_svg_errors_skipped={svg_baseline_errors} failures={}",
        failures.len()
    );
    assert!(failures.is_empty(), "{} failures, first: {:#?}", failures.len(), &failures[..failures.len().min(10)]);
}

#[test]
fn svg_samples_match_text() {
    let Some(parity) = parity_dir() else { return };
    let c4 = parity.join("c4");
    let root: &Path = &parity.join("..").join("..");
    let samples: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(c4.join("svg_samples.golden.json")).unwrap()).unwrap();
    for (key, expected) in samples {
        let (path, id) = key.rsplit_once('#').unwrap();
        let doc = parse_swf(&std::fs::read(root.join(path)).unwrap()).unwrap();
        let shape = &doc.shapes[&id.parse::<u16>().unwrap()];
        assert_eq!(&shape_to_svg(shape, DEFAULT_SCALE, Some(DEFAULT_BACKGROUND)), &expected, "{key}");
    }
}
