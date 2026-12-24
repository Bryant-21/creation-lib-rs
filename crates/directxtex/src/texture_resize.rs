//! Port of creation_lib.dds.batch_resize (`batch_resize`) and the packer's one-size case
//! (`resize_textures`: no upscaling, mips generated, Lanczos resampling, BC7 output).

use std::fs;
use std::path::{Path, PathBuf};

use crate::dds_io::save_dds_rgba;
use crate::{read_dds_probe, read_dds_rgba_image};

const DXGI_BC7_UNORM: u32 = 98;
const DXGI_BC7_UNORM_SRGB: u32 = 99;

#[derive(Debug, Default, PartialEq)]
pub struct ResizeReport {
    pub processed: usize,
    pub failed: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resample {
    Nearest,
    Box,
    Bilinear,
    Hamming,
    Bicubic,
    Lanczos,
}

impl Resample {
    /// Unknown names fall back to Lanczos.
    pub fn from_name(name: &str) -> Self {
        match name {
            "nearest" => Self::Nearest,
            "box" => Self::Box,
            "bilinear" => Self::Bilinear,
            "hamming" => Self::Hamming,
            "bicubic" => Self::Bicubic,
            _ => Self::Lanczos,
        }
    }

    fn support(self) -> f64 {
        match self {
            Self::Nearest | Self::Box => 0.5,
            Self::Bilinear | Self::Hamming => 1.0,
            Self::Bicubic => 2.0,
            Self::Lanczos => 3.0,
        }
    }

    fn kernel(self, x: f64) -> f64 {
        let ax = x.abs();
        match self {
            Self::Nearest | Self::Box => f64::from(u8::from((-0.5..0.5).contains(&x))),
            Self::Bilinear => (1.0 - ax).max(0.0),
            Self::Hamming if ax == 0.0 => 1.0,
            Self::Hamming if ax >= 1.0 => 0.0,
            Self::Hamming => {
                let px = std::f64::consts::PI * x;
                px.sin() / px * (0.54 + 0.46 * px.cos())
            }
            Self::Bicubic => {
                let a = -0.5;
                if ax < 1.0 {
                    ((a + 2.0) * ax - (a + 3.0)) * ax * ax + 1.0
                } else if ax < 2.0 {
                    (((ax - 5.0) * ax + 8.0) * ax - 4.0) * a
                } else {
                    0.0
                }
            }
            Self::Lanczos => lanczos3(x),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResizeOptions {
    /// Target max dimensions; zeros dropped, sorted, deduplicated.
    pub sizes: Vec<u32>,
    pub generate_mips: bool,
    pub no_upscale: bool,
    /// Write each size to `<output>/<size>/`.
    pub per_size_subfolders: bool,
    pub bc3_convert: bool,
    pub recurse: bool,
    pub method: Resample,
    /// Glob patterns (`*`, `?`) for directories to skip, matched on the relative path or its last part.
    pub ignore: Vec<String>,
    pub use_gpu: bool,
}

pub fn resize_textures(src_dir: &Path, dst_dir: &Path, max_px: u32, ignore: &[String]) -> ResizeReport {
    let opts = ResizeOptions {
        sizes: vec![max_px],
        generate_mips: true,
        no_upscale: true,
        per_size_subfolders: false,
        bc3_convert: false,
        recurse: true,
        method: Resample::Lanczos,
        ignore: ignore.to_vec(),
        use_gpu: true,
    };
    batch_resize(src_dir, dst_dir, &opts, &mut |_, _, _| {}, &|| false)
}

/// `progress(done, total, message)` runs after each (size, file) task; `cancel` stops before the next one.
// shortcut: sequential; parallelise once the GPU encoder is known thread-safe.
pub fn batch_resize(
    src_dir: &Path,
    dst_dir: &Path,
    opts: &ResizeOptions,
    progress: &mut dyn FnMut(usize, usize, &str),
    cancel: &dyn Fn() -> bool,
) -> ResizeReport {
    let mut report = ResizeReport::default();
    let mut sizes: Vec<u32> = opts.sizes.iter().copied().filter(|s| *s > 0).collect();
    sizes.sort_unstable();
    sizes.dedup();
    if sizes.is_empty() {
        return report;
    }
    let ignore: Vec<String> = opts
        .ignore
        .iter()
        .map(|p| p.trim().replace('\\', "/").trim_start_matches(['.', '/']).to_string())
        .filter(|p| !p.is_empty())
        .collect();
    let src_abs = std::path::absolute(src_dir).unwrap_or_else(|_| src_dir.to_path_buf());
    let dst_abs = std::path::absolute(dst_dir).unwrap_or_else(|_| dst_dir.to_path_buf());
    // An output dir inside the input is skipped so a re-run does not resize its own output.
    let skip_roots: Vec<PathBuf> = match dst_abs.strip_prefix(&src_abs) {
        Ok(rel) if opts.per_size_subfolders => sizes.iter().map(|s| rel.join(s.to_string())).collect(),
        Ok(rel) if !rel.as_os_str().is_empty() => vec![rel.to_path_buf()],
        _ => Vec::new(),
    };

    let mut files = Vec::new();
    collect_dds(src_dir, Path::new(""), &ignore, &skip_roots, opts.recurse, &mut files);
    if files.is_empty() {
        return report;
    }
    let dest_root = |size: u32| if opts.per_size_subfolders { dst_dir.join(size.to_string()) } else { dst_dir.to_path_buf() };
    for &size in &sizes {
        if let Err(err) = fs::create_dir_all(dest_root(size)) {
            report.failed = files.len() * sizes.len();
            report.errors.push(format!("ERROR creating {}: {err}", dest_root(size).display()));
            return report;
        }
    }

    let total = files.len() * sizes.len();
    let mut done = 0;
    for &size in &sizes {
        for rel in &files {
            if cancel() {
                return report;
            }
            done += 1;
            let message = match resize_one(&src_dir.join(rel), &dest_root(size).join(rel), size, opts) {
                Ok(true) => format!("Copied (no upscale): {}", rel.display()),
                Ok(false) => format!("Resized to {size}: {}", rel.display()),
                Err(err) => format!("ERROR {}: {err}", rel.display()),
            };
            if message.starts_with("ERROR") {
                report.failed += 1;
                report.errors.push(message.clone());
            } else {
                report.processed += 1;
            }
            progress(done, total, &message);
        }
    }
    report
}

fn collect_dds(dir: &Path, rel_dir: &Path, ignore: &[String], skip_roots: &[PathBuf], recurse: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let rel = rel_dir.join(entry.file_name());
        let Ok(file_type) = entry.file_type() else { continue };
        if file_type.is_dir() {
            if !recurse || skip_roots.contains(&rel) || is_ignored(&rel, ignore) {
                continue;
            }
            collect_dds(&entry.path(), &rel, ignore, skip_roots, recurse, out);
        } else if file_type.is_file() && entry.file_name().to_string_lossy().to_ascii_lowercase().ends_with(".dds") {
            out.push(rel);
        }
    }
}

fn is_ignored(rel_dir: &Path, ignore: &[String]) -> bool {
    let norm = rel_dir.to_string_lossy().replace('\\', "/");
    let base = norm.rsplit('/').next().unwrap_or(&norm);
    ignore
        .iter()
        .any(|pat| glob_match(pat.as_bytes(), norm.as_bytes()) || glob_match(pat.as_bytes(), base.as_bytes()))
}

// shortcut: only `*` and `?` are supported, no [] classes; add them if a pattern needs them.
fn glob_match(pat: &[u8], s: &[u8]) -> bool {
    match (pat.first(), s.first()) {
        (None, None) => true,
        (Some(b'*'), _) => glob_match(&pat[1..], s) || (!s.is_empty() && glob_match(pat, &s[1..])),
        (Some(b'?'), Some(_)) => glob_match(&pat[1..], &s[1..]),
        (Some(p), Some(c)) if p == c => glob_match(&pat[1..], &s[1..]),
        _ => false,
    }
}

/// `Ok(true)` when the file was copied unchanged (no upscale).
fn resize_one(src: &Path, dst: &Path, size: u32, opts: &ResizeOptions) -> Result<bool, String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let probe = read_dds_probe(src)?;
    let to_bc3 = opts.bc3_convert && matches!(probe.dxgi_format, DXGI_BC7_UNORM | DXGI_BC7_UNORM_SRGB);
    let max_dim = probe.width.max(probe.height);
    if opts.no_upscale && max_dim > 0 && max_dim <= size && !to_bc3 {
        source_vfs::copy(src, dst).map_err(|e| format!("copy failed: {e}"))?;
        return Ok(true);
    }
    let image = read_dds_rgba_image(src)?;
    let scale = size as f64 / image.width.max(image.height).max(1) as f64;
    // Only downscales: a larger target re-encodes at the original size.
    let (new_w, new_h) = if scale < 1.0 {
        (
            ((image.width as f64 * scale).round_ties_even() as u32).max(1),
            ((image.height as f64 * scale).round_ties_even() as u32).max(1),
        )
    } else {
        (image.width, image.height)
    };
    let rgba = if (new_w, new_h) == (image.width, image.height) {
        image.rgba
    } else {
        let (w, h) = (image.width as usize, image.height as usize);
        resize_rgba(&image.rgba, w, h, new_w as usize, new_h as usize, opts.method)
    };
    let format = if to_bc3 { "BC3_UNORM" } else { "BC7_UNORM" };
    save_dds_rgba(dst, new_w, new_h, &rgba, format, false, opts.generate_mips, opts.use_gpu)?;
    Ok(false)
}

/// Separable resize with premultiplied alpha and 8-bit intermediates, as Pillow's resize does.
/// Not bit-exact with Pillow: float weights instead of its fixed-point coefficients.
pub fn resize_rgba(src: &[u8], w: usize, h: usize, out_w: usize, out_h: usize, method: Resample) -> Vec<u8> {
    if method == Resample::Nearest {
        return nearest_rgba(src, w, h, out_w, out_h);
    }
    let premul: Vec<u8> = src
        .chunks_exact(4)
        .flat_map(|p| {
            let a = p[3] as f64 / 255.0;
            [(p[0] as f64 * a).round() as u8, (p[1] as f64 * a).round() as u8, (p[2] as f64 * a).round() as u8, p[3]]
        })
        .collect();
    let horizontal = resample_horizontal(&premul, w, h, out_w, method);
    let vertical = resample_vertical(&horizontal, out_w, out_h, method);
    vertical
        .chunks_exact(4)
        .flat_map(|p| {
            let a = p[3] as f64 / 255.0;
            let unpremul = |c: u8| if a == 0.0 { 0 } else { (c as f64 / a).round().clamp(0.0, 255.0) as u8 };
            [unpremul(p[0]), unpremul(p[1]), unpremul(p[2]), p[3]]
        })
        .collect()
}

fn nearest_rgba(src: &[u8], w: usize, h: usize, out_w: usize, out_h: usize) -> Vec<u8> {
    let pick = |o: usize, out_len: usize, in_len: usize| {
        (((o as f64 + 0.5) * in_len as f64 / out_len as f64) as usize).min(in_len - 1)
    };
    let mut out = Vec::with_capacity(out_w * out_h * 4);
    for oy in 0..out_h {
        let row = pick(oy, out_h, h) * w;
        for ox in 0..out_w {
            let i = (row + pick(ox, out_w, w)) * 4;
            out.extend_from_slice(&src[i..i + 4]);
        }
    }
    out
}

fn lanczos3(x: f64) -> f64 {
    let x = x.abs();
    if x >= 3.0 {
        return 0.0;
    }
    let sinc = |v: f64| if v == 0.0 { 1.0 } else { (std::f64::consts::PI * v).sin() / (std::f64::consts::PI * v) };
    sinc(x) * sinc(x / 3.0)
}

/// For each output index: first contributing input index and normalized weights.
fn filter_weights(in_len: usize, out_len: usize, method: Resample) -> Vec<(usize, Vec<f64>)> {
    let scale = in_len as f64 / out_len as f64;
    let filter_scale = scale.max(1.0);
    let support = method.support() * filter_scale;
    (0..out_len)
        .map(|o| {
            let center = (o as f64 + 0.5) * scale;
            let first = (center - support + 0.5).floor().max(0.0) as usize;
            let end = ((center + support + 0.5).floor().max(0.0) as usize).min(in_len);
            let mut weights: Vec<f64> =
                (first..end).map(|x| method.kernel((x as f64 - center + 0.5) / filter_scale)).collect();
            let total: f64 = weights.iter().sum();
            if total != 0.0 {
                weights.iter_mut().for_each(|v| *v /= total);
            }
            (first, weights)
        })
        .collect()
}

fn to_u8(v: f64) -> u8 {
    v.round().clamp(0.0, 255.0) as u8
}

fn resample_horizontal(src: &[u8], w: usize, h: usize, out_w: usize, method: Resample) -> Vec<u8> {
    let weights = filter_weights(w, out_w, method);
    let mut out = vec![0u8; out_w * h * 4];
    for y in 0..h {
        for (ox, (first, ws)) in weights.iter().enumerate() {
            for c in 0..4 {
                let acc: f64 =
                    ws.iter().enumerate().map(|(j, wt)| wt * src[((y * w) + first + j) * 4 + c] as f64).sum();
                out[(y * out_w + ox) * 4 + c] = to_u8(acc);
            }
        }
    }
    out
}

fn resample_vertical(src: &[u8], w: usize, out_h: usize, method: Resample) -> Vec<u8> {
    let in_h = src.len() / (w * 4);
    let weights = filter_weights(in_h, out_h, method);
    let mut out = vec![0u8; w * out_h * 4];
    for (oy, (first, ws)) in weights.iter().enumerate() {
        for x in 0..w {
            for c in 0..4 {
                let acc: f64 =
                    ws.iter().enumerate().map(|(j, wt)| wt * src[((first + j) * w + x) * 4 + c] as f64).sum();
                out[(oy * w + x) * 4 + c] = to_u8(acc);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempRoot(PathBuf);
    impl TempRoot {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_dds(path: &Path, w: u32, h: u32, format: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        save_dds_rgba(path, w, h, &[40u8, 80, 120, 255].repeat((w * h) as usize), format, false, false, false).unwrap();
    }

    #[test]
    fn batch_resize_sizes_subfolders_copy_bc3_and_skip_own_output() {
        let root = std::env::temp_dir().join(format!("mk_batch_resize_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src = TempRoot(root);
        write_dds(&src.path().join("big.dds"), 64, 32, "BC7_UNORM");
        write_dds(&src.path().join("sub/small.dds"), 8, 8, "BC1_UNORM");
        write_dds(&src.path().join("temp/skip.dds"), 8, 8, "BC1_UNORM");
        let out = src.path().join("out");
        write_dds(&out.join("16/stale.dds"), 8, 8, "BC1_UNORM");
        let opts = ResizeOptions {
            sizes: vec![32, 16, 0, 16],
            generate_mips: false,
            no_upscale: true,
            per_size_subfolders: true,
            bc3_convert: true,
            recurse: true,
            method: Resample::from_name("bicubic"),
            ignore: vec!["temp".into()],
            use_gpu: false,
        };
        let mut messages = Vec::new();
        let report = batch_resize(src.path(), &out, &opts, &mut |d, t, m| messages.push(format!("{d}/{t} {m}")), &|| false);
        assert_eq!((report.processed, report.failed), (4, 0), "{:?}", report.errors);
        assert_eq!(messages.len(), 4);
        assert!(messages.iter().any(|m| m.starts_with("1/4 Resized to 16: big.dds") || m.contains("Resized to 16: big.dds")));
        assert!(messages.iter().any(|m| m.contains("Copied (no upscale): sub")));
        let big16 = read_dds_probe(&out.join("16/big.dds")).unwrap();
        assert_eq!((big16.width, big16.height, big16.dxgi_format), (16, 8, 77)); // BC3_UNORM
        assert_eq!(read_dds_probe(&out.join("32/big.dds")).unwrap().dxgi_format, 77);
        assert_eq!(source_vfs::read(out.join("16/sub/small.dds")).unwrap(), source_vfs::read(src.path().join("sub/small.dds")).unwrap());
        assert!(!out.join("16/temp").exists() && !out.join("16/16").exists());

        let cancelled = batch_resize(src.path(), &out, &opts, &mut |_, _, _| {}, &|| true);
        assert_eq!(cancelled, ResizeReport::default());
    }

    fn list_dds(root: &Path) -> Vec<String> {
        fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
                if source_vfs::is_dir(&entry.path()) {
                    walk(&entry.path(), &child, out);
                } else if name.to_ascii_lowercase().ends_with(".dds") {
                    out.push(child);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, "", &mut out);
        out.sort();
        out
    }

    // Inputs are c6/resize_in under MK_PARITY_DIR. Resampling is not bit-exact with Pillow, so the check is a mean-abs-diff
    // tolerance on decoded RGBA.
    #[test]
    fn resize_matches_python_baseline_within_tolerance() {
        let Some(dir) = std::env::var_os("MK_PARITY_DIR").map(PathBuf::from) else { return };
        let tsv = source_vfs::read_to_string(dir.join("c6").join("resize.tsv")).unwrap();
        let golden_processed: usize =
            tsv.lines().find_map(|l| l.strip_prefix("processed\t")).unwrap().parse().unwrap();
        let out_dir = std::env::temp_dir().join(format!("mk_c6_resize_{}", std::process::id()));
        let _ = fs::remove_dir_all(&out_dir);

        let report = resize_textures(&dir.join("c6").join("resize_in"), &out_dir, 64, &["Effects".to_string()]);
        assert_eq!((report.processed, report.failed), (golden_processed, 0), "{:?}", report.errors);

        let baseline_files = list_dds(&dir.join("c6").join("resize_baseline"));
        assert_eq!(list_dds(&out_dir), baseline_files);
        let mut worst = 0.0f64;
        for rel in &baseline_files {
            let want = crate::read_dds_rgba_image(&dir.join("c6").join("resize_baseline").join(rel)).unwrap();
            let got = crate::read_dds_rgba_image(&out_dir.join(rel)).unwrap();
            assert_eq!((got.width, got.height), (want.width, want.height), "{rel}");
            let diff = got.rgba.iter().zip(&want.rgba).map(|(a, b)| (f64::from(*a) - f64::from(*b)).abs()).sum::<f64>()
                / got.rgba.len() as f64;
            eprintln!("{rel}: {}x{} mean abs diff {diff:.3}", got.width, got.height);
            worst = worst.max(diff);
        }
        fs::remove_dir_all(&out_dir).ok();
        assert!(worst <= 4.0, "worst mean abs diff {worst:.3}");
    }
}
