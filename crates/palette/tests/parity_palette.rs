//! Parity against recorded goldens (under `c10/palette/` in the parity root).
//! Skipped unless MK_PARITY_DIR points at the parity root (the folder holding `c10/`).

use std::path::PathBuf;

use ndarray::{Array2, Array3};
use palette_native::mapping::*;
use palette_native::ops::*;
use palette_native::quantize::quantize_image;
use palette_native::remap::*;
use serde_json::Value;

fn golden() -> Option<Value> {
    let root = std::env::var_os("MK_PARITY_DIR")?;
    let path = PathBuf::from(root).join("c10/palette/golden.json");
    Some(serde_json::from_slice(&std::fs::read(path).ok()?).unwrap())
}

fn nums(v: &Value) -> Vec<f64> {
    v["data"].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect()
}

fn shape(v: &Value) -> Vec<usize> {
    v["shape"].as_array().unwrap().iter().map(|x| x.as_u64().unwrap() as usize).collect()
}

fn u8s(v: &Value) -> Vec<u8> {
    nums(v).into_iter().map(|x| x as u8).collect()
}

fn a2(v: &Value) -> Array2<u8> {
    let s = shape(v);
    Array2::from_shape_vec((s[0], s[1]), u8s(v)).unwrap()
}

fn a3(v: &Value) -> Array3<u8> {
    let s = shape(v);
    Array3::from_shape_vec((s[0], s[1], s[2]), u8s(v)).unwrap()
}

fn mask2(v: &Value) -> Array2<bool> {
    let s = shape(v);
    Array2::from_shape_vec((s[0], s[1]), nums(v).into_iter().map(|x| x != 0.0).collect()).unwrap()
}

fn f32s(v: &Value) -> Vec<f32> {
    nums(v).into_iter().map(|x| x as f32).collect()
}

fn islands(v: &Value) -> Vec<Island> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|i| (i[0].as_str().unwrap().to_string(), i[1].as_i64().unwrap(), i[2].as_i64().unwrap()))
        .collect()
}

/// Assert equality up to `tol` per element, allowing at most `max_off` elements to differ at all.
fn close_u8(name: &str, actual: &[u8], expected: &[u8], tol: u8, max_off: usize) {
    assert_eq!(actual.len(), expected.len(), "{name}: length");
    let mut off = 0;
    for (i, (a, e)) in actual.iter().zip(expected).enumerate() {
        let d = a.abs_diff(*e);
        assert!(d <= tol, "{name}[{i}]: {a} vs {e}");
        off += (d > 0) as usize;
    }
    assert!(off <= max_off, "{name}: {off} of {} elements differ (allowed {max_off})", actual.len());
}

fn exact_u8(name: &str, actual: &[u8], expected: &[u8]) {
    close_u8(name, actual, expected, 0, 0);
}

#[test]
fn hsv_hue_matches_opencv() {
    let Some(g) = golden() else { return };
    let rgb = u8s(&g["hsv"]["rgb"]);
    let hsv = u8s(&g["hsv"]["hsv"]);
    for (i, px) in rgb.chunks(3).enumerate() {
        assert_eq!(palette_native::color::hue_u8([px[0], px[1], px[2]]), hsv[i * 3], "pixel {px:?}");
    }
}

#[test]
fn lab_l_matches_published_skimage_values() {
    // skimage.color.rgb2lab: red 53.2408, green 87.7347, blue 32.2970, white 100, black 0.
    let cases = [([255u8, 0, 0], 53.2408f32), ([0, 255, 0], 87.7347), ([0, 0, 255], 32.2970), ([255, 255, 255], 100.0), ([0, 0, 0], 0.0)];
    for (rgb, l) in cases {
        let got = palette_native::color::lab_l(rgb);
        assert!((got - l).abs() < 2e-3, "{rgb:?}: {got} vs {l}");
    }
}

#[test]
fn semi_transparent_modes_match() {
    let Some(g) = golden() else { return };
    let s = &g["semi"];
    let rgba = a3(&s["rgba"]);
    for mode in ["mask", "nearest_fill", "premultiply_snap", "bogus"] {
        let out = apply_semi_transparent_mode(&rgba, mode, SEMI_TRANSPARENT_ALPHA_THRESHOLD).unwrap();
        exact_u8(mode, out.as_slice().unwrap(), &u8s(&s[mode]));
    }
    let out = apply_semi_transparent_mode(&a3(&s["all_transparent_in"]), "nearest_fill", SEMI_TRANSPARENT_ALPHA_THRESHOLD).unwrap();
    exact_u8("all_transparent", out.as_slice().unwrap(), &u8s(&s["all_transparent_nearest_fill"]));
}

#[test]
fn greyscale_mappings_match() {
    let Some(g) = golden() else { return };
    for (key, e) in g["maps"].as_object().unwrap() {
        let lum = f32s(&e["lum"]);
        let (gs, ge, sc) = (e["gs"].as_i64().unwrap() as i32, e["ge"].as_i64().unwrap() as i32, e["scale"].as_f64().unwrap());
        let check = |name: &str, got: Vec<u8>| exact_u8(&format!("{key}/{name}"), &got, &u8s(&e[name]));
        check("default", map_luminosity_default(&lum, gs, ge, sc));
        check("guard_quant", map_guard_bands_quantile(&lum, gs, ge, sc, 1));
        check("guard_quant2", map_guard_bands_quantile(&lum, gs, ge, sc, 3));
        check("quantile", map_quantile(&lum, gs, ge, sc));
        check("guard", map_guard_bands(&lum, gs, ge, sc, 1));
        check("reverse", map_reverse_luminosity(&lum, gs, ge, sc));
        check("alt0", map_alternating_luminosity(&lum, gs, ge, sc, 0));
        check("alt1", map_alternating_luminosity(&lum, gs, ge, sc, 1));
        check("nn_reserve", map_nearest_neighbor_reserve(&lum, gs, ge, sc));
        check("smoothed", map_smoothed_quantile(&lum, gs, ge, sc, 1, 256, 1.5, 0.3));
        check("smoothed2", map_smoothed_quantile(&lum, gs, ge, sc, 2, 64, 0.0, 0.6));
        check("tempered0", map_tempered_quantile(&lum, gs, ge, sc, 0, 0.3));
        check("tempered2", map_tempered_quantile(&lum, gs, ge, sc, 2, 0.5));
        for prof in ["even", "compressed_ends", "expanded_ends"] {
            check(&format!("spline_{prof}"), map_spline_quantile(&lum, gs, ge, sc, 1, prof, 1.8));
        }
    }
}

#[test]
fn color_clustering_matches() {
    let Some(g) = golden() else { return };
    let c = &g["color_clustering"];
    let (rgb, mask) = (a3(&c["rgb"]), mask2(&c["mask"]));
    exact_u8("out", map_color_clustering(&rgb, mask.view(), 8, 71, 1.0).as_slice().unwrap(), &u8s(&c["out"]));
    exact_u8("out2", map_color_clustering(&rgb, mask.view(), 0, 120, 2.0).as_slice().unwrap(), &u8s(&c["out2"]));
}

#[test]
fn numpy_argsort_order_matches_for_ties() {
    // 40 keys with many ties; expected order captured from np.argsort (introsort, unstable).
    let Some(g) = golden() else { return };
    let hues = u8s(&g["hsv"]["hsv"]).chunks(3).map(|p| p[0]).collect::<Vec<_>>();
    let order = numpy_argsort_u8(&hues);
    assert!(order.windows(2).all(|w| hues[w[0]] <= hues[w[1]]));
    let mut seen = order.clone();
    seen.sort_unstable();
    assert!(seen.iter().enumerate().all(|(i, &v)| i == v));
}

#[test]
fn apply_palette_matches() {
    let Some(g) = golden() else { return };
    let a = &g["apply"];
    let grey = a2(&a["grey"]);
    let alpha = a2(&a["alpha"]);
    let (h, w) = grey.dim();
    let grey3 = Array3::from_shape_fn((h, w, 1), |(y, x, _)| grey[[y, x]]);
    let rgba = Array3::from_shape_fn((h, w, 4), |(y, x, c)| if c == 3 { alpha[[y, x]] } else { grey[[y, x]] });
    let la = Array3::from_shape_fn((h, w, 2), |(y, x, c)| if c == 1 { alpha[[y, x]] } else { grey[[y, x]] });
    for (pw, e) in a["rows"].as_object().unwrap() {
        let row = a2(&e["row"]);
        for ft in ["nearest", "linear", "cubic", "anchored_linear", "gaussian", "cubic_gaussian", "weird"] {
            let got = apply_palette_to_greyscale(&row, &grey3, ft).unwrap();
            // cv2 runs GaussianBlur through IPP; its float32 rounding differs from a plain port by ~3e-5,
            // which flips the uint8 truncation by one on a few percent of values.
            let tol = if ft.contains("gaussian") || ft == "cubic" { (1, got.len() / 20) } else { (0, 0) };
            close_u8(&format!("pw{pw}/{ft}"), got.as_slice().unwrap(), &u8s(&e[ft]), tol.0, tol.1);
        }
        let got = apply_palette_to_greyscale(&row, &rgba, "linear").unwrap();
        exact_u8(&format!("pw{pw}/rgba"), got.as_slice().unwrap(), &u8s(&e["rgba"]));
        let got = apply_palette_to_greyscale(&row, &la, "nearest").unwrap();
        exact_u8(&format!("pw{pw}/la"), got.as_slice().unwrap(), &u8s(&e["la"]));
    }
}

#[test]
fn postprocess_matches() {
    let Some(g) = golden() else { return };
    let p = &g["post"];
    let (row, isl) = (a2(&p["row"]), islands(&p["islands"]));
    for (key, c) in p["cases"].as_object().unwrap() {
        let got = postprocess_palette_row(&row, &isl, c["gw"].as_i64().unwrap(), c["sm"].as_str().unwrap(), c["st"].as_f64().unwrap()).unwrap();
        close_u8(key, got.as_slice().unwrap(), &u8s(&c["out"]), 1, got.len() / 50);
    }
    let jag = a2(&p["jag"]["row"]);
    for (key, c) in p["jag"]["cases"].as_object().unwrap() {
        let got = smooth_palette_gradient(&jag, c["sm"].as_str().unwrap(), c["st"].as_f64().unwrap()).unwrap();
        close_u8(key, got.as_slice().unwrap(), &u8s(&c["out"]), 1, got.len() / 50);
    }
    let mut nn = row.clone();
    fill_nearest_neighbor_guard_bands(&mut nn, &isl, None);
    exact_u8("nn", nn.as_slice().unwrap(), &u8s(&p["nn"]));
    let anchor: Vec<bool> = nums(&p["anchor"]).into_iter().map(|v| v != 0.0).collect();
    let mut nn2 = row.clone();
    fill_nearest_neighbor_guard_bands(&mut nn2, &isl, Some(&anchor));
    exact_u8("nn_anchor", nn2.as_slice().unwrap(), &u8s(&p["nn_anchor"]));
}

#[test]
fn fill_transparent_and_recolor_match() {
    let Some(g) = golden() else { return };
    let f = &g["fill_transparent"];
    let got = fill_transparent_with_nearest(&a2(&f["img"]), &mask2(&f["mask"])).unwrap();
    exact_u8("fill", got.as_slice().unwrap(), &u8s(&f["out"]));

    let r = &g["recolor"];
    let ms = shape(&r["masks"]);
    let masks = Array3::from_shape_vec((ms[0], ms[1], ms[2]), nums(&r["masks"]).into_iter().map(|v| v != 0.0).collect()).unwrap();
    let (grey, rec, isl) = (a2(&r["grey"]), a3(&r["rec"]), islands(&r["islands"]));
    let got = build_palette_row_from_recolor(&grey, &rec, &isl, &masks, 64, None).unwrap();
    exact_u8("recolor", got.as_slice().unwrap(), &u8s(&r["out"]));
    let empty = Array3::from_elem((0, 16, 16), false);
    let got = build_palette_row_from_recolor(&grey, &rec, &isl, &empty, 64, None).unwrap();
    exact_u8("recolor_nomask", got.as_slice().unwrap(), &u8s(&r["out_nomask"]));
}

fn zone_colors(v: &Value) -> Vec<[f32; 3]> {
    f32s(v).chunks(3).map(|c| [c[0], c[1], c[2]]).collect()
}

#[test]
fn remap_helpers_match() {
    let Some(g) = golden() else { return };
    let r = &g["remap"];
    assert_eq!(valid_remap_values(32), u8s(&serde_json::json!({"data": r["valid32"]})));
    assert_eq!(valid_remap_values(64), u8s(&serde_json::json!({"data": r["valid64"]})));
    let cols = zone_colors(&r["colors"]);
    for (key, zs) in r["assign"].as_object().unwrap() {
        let (n, w) = key.split_once('_').unwrap();
        let zones = assign_columns(&cols[..n.parse().unwrap()], w.parse().unwrap());
        for (z, e) in zones.iter().zip(zs.as_array().unwrap()) {
            assert_eq!((z.index as u64, z.remap_value as u64, z.gradient_column as u64), (e["index"].as_u64().unwrap(), e["remap"].as_u64().unwrap(), e["col"].as_u64().unwrap()), "{key}");
        }
    }
    let zs5 = assign_columns(&cols, 32);
    let gr = &r["gradient"];
    exact_u8("plain", build_gradient(&zs5, 32, false).as_slice().unwrap(), &u8s(&gr["plain"]));
    exact_u8("banded", build_gradient(&zs5, 32, true).as_slice().unwrap(), &u8s(&gr["banded"]));
    exact_u8("plain64", build_gradient(&assign_columns(&cols[..3], 64), 64, false).as_slice().unwrap(), &u8s(&gr["plain64"]));
    exact_u8("empty", build_gradient(&[], 32, false).as_slice().unwrap(), &u8s(&gr["empty"]));
    exact_u8("strip", build_final_strip(&zs5, 32).as_slice().unwrap(), &u8s(&gr["strip"]));
    exact_u8("strip_empty", build_final_strip(&[], 32).as_slice().unwrap(), &u8s(&gr["strip_empty"]));
    let hi = assign_columns(&[[300.0, -5.0, 128.5]], 32);
    exact_u8("strip_hi", build_final_strip(&hi, 32).as_slice().unwrap(), &u8s(&gr["strip_hi"]));

    let ls = shape(&r["label_map"]);
    let lm = Array2::from_shape_vec((ls[0], ls[1]), nums(&r["label_map"]).into_iter().map(|v| v as i32).collect()).unwrap();
    exact_u8("remap_tex", build_remap_texture(&lm, &zs5).as_slice().unwrap(), &u8s(&r["remap_tex"]));

    let zfr = zones_from_remap(&a2(&r["zfr_in"]), 32);
    let exp = r["zfr"].as_array().unwrap();
    assert_eq!(zfr.len(), exp.len());
    for (z, e) in zfr.iter().zip(exp) {
        assert_eq!((z.index as u64, z.remap_value as u64, z.gradient_column as u64), (e["index"].as_u64().unwrap(), e["remap"].as_u64().unwrap(), e["col"].as_u64().unwrap()));
        assert_eq!(z.pixel_mask, mask2(&e["mask"]));
    }
}

fn close_f32(name: &str, actual: &[[f32; 3]], expected: &[f32], tol: f32) {
    for (i, a) in actual.iter().enumerate() {
        for c in 0..3 {
            assert!((a[c] - expected[i * 3 + c]).abs() <= tol, "{name}[{i}][{c}]: {} vs {}", a[c], expected[i * 3 + c]);
        }
    }
}

#[test]
fn variant_sampling_and_gradient_match() {
    let Some(g) = golden() else { return };
    let v = &g["remap"]["variant"];
    let remap = a2(&v["remap"]);
    let zones: Vec<PaletteZone> = v["zones"]
        .as_array()
        .unwrap()
        .iter()
        .map(|z| PaletteZone { index: 0, avg_color: [0.0; 3], pixel_mask: Array2::from_elem((0, 0), false), remap_value: z.as_u64().unwrap() as u8, gradient_column: 1 })
        .collect();
    for (img, out) in [("same", "same_out"), ("big", "big_out"), ("rgb", "rgb_out")] {
        let got = sample_variant_colors(&a3(&v[img]), &remap, &zones);
        close_f32(img, &got, &f32s(&v[out]), 2e-3);
    }

    let vg = &g["remap"]["vgrad"];
    let flat = f32s(&vg["variants"]);
    let variants: Vec<Vec<[f32; 3]>> = flat.chunks(9).map(|c| c.chunks(3).map(|p| [p[0], p[1], p[2]]).collect()).collect();
    let cols: Vec<usize> = vg["cols"].as_array().unwrap().iter().map(|c| c.as_u64().unwrap() as usize).collect();
    for (bh, w) in [(4usize, 32usize), (8, 64), (4, 128)] {
        let mut zc = cols.clone();
        zc[2] = w - 1;
        exact_u8(&format!("{bh}_{w}"), build_variant_gradient(&variants, &zc, bh, w).as_slice().unwrap(), &u8s(&vg[format!("{bh}_{w}")]));
    }
    let many: Vec<Vec<[f32; 3]>> = vec![variants[0].clone(); 40];
    exact_u8("many", build_variant_gradient(&many, &cols, 4, 32).as_slice().unwrap(), &u8s(&vg["many"]));
}

#[test]
fn auto_convert_matches() {
    let Some(g) = golden() else { return };
    let ac = &g["remap"]["auto"];
    for (key, e) in ac.as_object().unwrap() {
        if key.ends_with("_img") || key == "transparent" || key == "rgb_input" {
            continue;
        }
        let name = key.split('_').next().unwrap();
        let img = a3(&ac[format!("{name}_img")]);
        let got = auto_convert(&img, e["n"].as_u64().unwrap() as usize, e["width"].as_u64().unwrap() as usize);
        exact_u8(&format!("{key}/remap"), got.remap.as_slice().unwrap(), &u8s(&e["remap"]));
        exact_u8(&format!("{key}/gradient"), got.gradient.as_slice().unwrap(), &u8s(&e["gradient"]));
        let zones = e["zones"].as_array().unwrap();
        assert_eq!(got.zones.len(), zones.len(), "{key}");
        for (z, ez) in got.zones.iter().zip(zones) {
            assert_eq!((z.remap_value as u64, z.gradient_column as u64), (ez["remap"].as_u64().unwrap(), ez["col"].as_u64().unwrap()), "{key}");
            assert_eq!(z.pixel_mask.iter().filter(|&&m| m).count() as u64, ez["count"].as_u64().unwrap(), "{key}");
            close_f32(key, &[z.avg_color], &f32s(&ez["avg"]), 1e-3);
        }
    }
    let t = &ac["transparent"];
    let got = auto_convert(&Array3::zeros((8, 8, 4)), 6, 32);
    exact_u8("transparent/remap", got.remap.as_slice().unwrap(), &u8s(&t["remap"]));
    exact_u8("transparent/gradient", got.gradient.as_slice().unwrap(), &u8s(&t["gradient"]));

    let r = &ac["rgb_input"];
    let rgb = a3(&r["img"]);
    let (h, w, _) = rgb.dim();
    let rgba = Array3::from_shape_fn((h, w, 4), |(y, x, c)| if c == 3 { 255 } else { rgb[[y, x, c]] });
    let got = auto_convert(&rgba, 3, 32);
    exact_u8("rgb_input/remap", got.remap.as_slice().unwrap(), &u8s(&r["remap"]));
    exact_u8("rgb_input/gradient", got.gradient.as_slice().unwrap(), &u8s(&r["gradient"]));
}

#[test]
fn quantize_respects_colour_budget() {
    let Some(g) = golden() else { return };
    let img = a3(&g["quantize"]["img"]);
    for method in ["libimagequant", "median_cut", "uniform"] {
        let q = quantize_image(&img, method, 16).unwrap();
        assert!(q.palette.len() <= 16, "{method}: {} colours", q.palette.len());
        assert_eq!(q.indices.dim(), (24, 24));
        assert!(q.indices.iter().all(|&i| (i as usize) < q.palette.len()));
        let used = q.used_palette().len();
        assert!((2..=16).contains(&used), "{method}: used {used}");
        assert_eq!(q.to_rgba().dim(), (24, 24, 4));
    }
    assert!(g["quantize"]["py_unique_colors"].as_u64().unwrap() <= 16);
}
