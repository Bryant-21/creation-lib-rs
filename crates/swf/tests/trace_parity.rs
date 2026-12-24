//! Parity of `trace_image_file` against recorded output (vtracer wheel 0.6.15, visioncortex 0.8.10). Rust uses
//! vtracer crate 0.6.5 + visioncortex 0.8.10. Goldens: `data/parity/c14/swf_trace/`. Gated on `MK_PARITY_DIR`.

use std::path::PathBuf;

use serde_json::Value;
use swf_native::svg_io::shape_to_svg;
use swf_native::trace::{TraceSettings, trace_image, trace_image_file};

#[test]
fn trace_matches_baseline() {
    let Some(dir) = std::env::var_os("MK_PARITY_DIR").map(|d| PathBuf::from(d).join("c14").join("swf_trace")) else {
        eprintln!("MK_PARITY_DIR not set; skipping");
        return;
    };
    let golden: Value = serde_json::from_slice(&std::fs::read(dir.join("golden.json")).unwrap()).unwrap();
    for (name, want) in golden.as_object().unwrap() {
        let shapes = trace_image_file(&dir.join(format!("{name}.png")), &TraceSettings::default()).unwrap();
        assert_eq!(shapes.len() as u64, want["shape_count"].as_u64().unwrap(), "{name}");
        for (shape, want_svg) in shapes.iter().zip(want["svgs"].as_array().unwrap()) {
            assert_eq!(shape_to_svg(shape, 1.0, None), want_svg.as_str().unwrap(), "{name}");
        }
    }
}

#[test]
fn all_white_or_bad_buffer() {
    let white = vec![255u8; 4 * 4 * 4];
    assert_eq!(trace_image(&white, 4, 4, &TraceSettings::default()).unwrap().len(), 0);
    assert!(trace_image(&white, 5, 4, &TraceSettings::default()).is_err());
}
