use crate::error::{Result, WorldRendererError};
use crate::model::{OfflineRenderJob, Report, WorldScene};
use crate::query;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

pub fn render_offline(scene: &WorldScene, job: OfflineRenderJob) -> Result<Report> {
    if job.width == 0 || job.height == 0 {
        return Err(WorldRendererError::Message(
            "width and height must be positive".to_string(),
        ));
    }

    Ok(Report::ok(json!({
        "output_path": job.output_path,
        "width": job.width,
        "height": job.height,
        "worldspace": scene.worldspace,
    }))
    .with_count("instances", scene.instances.len() as u64)
    .with_count("terrain_tiles", scene.terrain_tiles.len() as u64)
    .with_count("water_surfaces", scene.water_surfaces.len() as u64)
    .with_count("markers", scene.markers.len() as u64)
    .with_timing("culling", 0.0)
    .with_timing("draw", 0.0))
}

pub fn render_world_scene_offscreen(scene: &WorldScene, job: &OfflineRenderJob) -> Result<Report> {
    let report = render_offline(scene, job.clone())?;
    let output_path = Path::new(&job.output_path);
    if report.ok && !output_path.exists() {
        if let Some(parent) = output_path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|err| io_error(parent, err))?;
        }
        std::fs::write(output_path, preview_png(scene, job)?)
            .map_err(|err| io_error(output_path, err))?;
    }
    Ok(report)
}

/// The `--report` file as written: `json.dumps(indent=2, sort_keys=True)` through `write_text`,
/// which uses CRLF on Windows.
pub fn report_file_text(report: &Report) -> String {
    let value = serde_json::to_value(report).expect("Report is plain data and always serializes");
    let text = mk_core::py_json::dumps_indent2_sorted(&value);
    if cfg!(windows) { text.replace('\n', "\r\n") } else { text }
}

fn io_error(path: &Path, err: std::io::Error) -> WorldRendererError {
    WorldRendererError::Message(format!("{}: {err}", path.display()))
}

fn preview_png(scene: &WorldScene, job: &OfflineRenderJob) -> Result<Vec<u8>> {
    let width = job.width as usize;
    let height = job.height as usize;
    let counts = visible_counts(scene, job);
    let terrain = counts.get("terrain").copied().unwrap_or(0);
    let statics = counts.get("static").or_else(|| counts.get("statics")).copied().unwrap_or(0);
    let water = counts.get("water").copied().unwrap_or(0);
    let markers = counts.get("marker").or_else(|| counts.get("markers")).copied().unwrap_or(0);
    let seed = (terrain + statics + water + markers).max(1) as usize;
    let marker_tile_width = (width / 16).max(1);
    let marker_tile_height = (height / 12).max(1);
    let horizon_span = height.saturating_sub(1).max(1) as f64;
    let sweep_span = width.saturating_sub(1).max(1) as f64;

    let mut rows = Vec::with_capacity(height * (1 + width * 4));
    for y in 0..height {
        rows.push(0);
        let horizon = y as f64 / horizon_span;
        for x in 0..width {
            let sweep = x as f64 / sweep_span;
            let mut r = ((36.0 + statics as f64 * 13.0 + sweep * 90.0) % 256.0) as u8;
            let mut g = ((58.0 + terrain as f64 * 17.0 + (1.0 - horizon) * 80.0) % 256.0) as u8;
            let mut b = ((72.0 + water as f64 * 23.0 + horizon * 120.0) % 256.0) as u8;
            if markers > 0 && ((x / marker_tile_width) + (y / marker_tile_height)).is_multiple_of(seed) {
                r = 255;
                g = 216;
                b = 96;
            }
            rows.extend([r, g, b, 255]);
        }
    }
    png_rgba(job.width, job.height, &rows)
}

fn visible_counts(scene: &WorldScene, job: &OfflineRenderJob) -> BTreeMap<String, u64> {
    let report = query::query_visible(
        scene,
        job.camera.unwrap_or_default(),
        job.settings.clone().unwrap_or_default(),
    );
    let mut counts = BTreeMap::new();
    let batches = report.data.get("batches").and_then(Value::as_array);
    for batch in batches.into_iter().flatten() {
        let kind = batch.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind.is_empty() {
            continue;
        }
        let instances = batch.get("instance_count").and_then(Value::as_u64).unwrap_or(0);
        *counts.entry(kind.to_string()).or_insert(0) += instances;
    }
    counts
}

/// Standard zlib through libz-sys, as CPython's `zlib.compress` links it, so IDAT stays byte-stable. flate2 is not
/// used: the workspace enables its zlib-ng backend, which deflates to different bytes.
fn zlib_compress(input: &[u8]) -> Result<Vec<u8>> {
    let mut length = unsafe { libz_sys::compressBound(input.len() as libz_sys::uLong) };
    let mut output = vec![0u8; length as usize];
    let status = unsafe {
        libz_sys::compress2(
            output.as_mut_ptr(),
            &mut length,
            input.as_ptr(),
            input.len() as libz_sys::uLong,
            6,
        )
    };
    if status != libz_sys::Z_OK {
        return Err(WorldRendererError::Message(format!("zlib compress2 failed: {status}")));
    }
    output.truncate(length as usize);
    Ok(output)
}

fn png_rgba(width: u32, height: u32, rows: &[u8]) -> Result<Vec<u8>> {
    let mut header = Vec::with_capacity(13);
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, 6, 0, 0, 0]);

    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    push_chunk(&mut png, b"IHDR", &header);
    push_chunk(&mut png, b"IDAT", &zlib_compress(rows)?);
    push_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn push_chunk(png: &mut Vec<u8>, name: &[u8; 4], payload: &[u8]) {
    png.extend((payload.len() as u32).to_be_bytes());
    png.extend(name);
    png.extend(payload);
    png.extend(crc32(name.iter().chain(payload)).to_be_bytes());
}

fn crc32<'a>(bytes: impl Iterator<Item = &'a u8>) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}
