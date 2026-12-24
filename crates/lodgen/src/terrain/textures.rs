use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};

use crate::asset_source::{self, ResolvedAsset};
use crate::descriptors::QuadDesc;
use crate::input::{LayerTexture, WorldspaceInput};
use crate::progress::LodPaths;
use crate::settings::{Format, LodSettings, TerrainSettings};

const EPS: f32 = f32::EPSILON;
const MAX_SOURCE_EDGE: u32 = 16384;
const POSTS: usize = 33;
const ALPHA_POSTS: usize = 17;
const FALLBACK_DIFFUSE: [u8; 4] = [55, 55, 55, 255];
const FLAT_MSN: [u8; 4] = [128, 255, 128, 255];

pub struct CompositeTile {
    pub width: u32,
    pub height: u32,
    pub normal_width: u32,
    pub normal_height: u32,
    pub diffuse_rgba: Vec<u8>,
    pub normal_rgba: Vec<u8>,
    pub warnings: Vec<String>,
}

pub(crate) fn lod_index(level: i32) -> usize {
    match level {
        ..4 | 4 => 0,
        8 => 1,
        16 => 2,
        _ => 3,
    }
}

pub(crate) fn format_to_dxgi(format: &Format) -> &'static str {
    match format {
        Format::Bc1 | Format::Bgr565 => "BC1_UNORM",
        Format::Bc2 => "BC2_UNORM",
        Format::Bc3 => "BC3_UNORM",
        Format::Bc5 => "BC5_UNORM",
        Format::Bc7 => "BC7_UNORM",
        Format::Rgba8 => "R8G8B8A8_UNORM",
    }
}

#[derive(Clone)]
pub struct SourceTexture {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl SourceTexture {
    pub fn sample_wrapped(&self, u: f32, v: f32) -> [u8; 4] {
        self.sample(u.rem_euclid(1.0), v.rem_euclid(1.0))
    }

    fn sample(&self, u: f32, v: f32) -> [u8; 4] {
        let at = (index(v, self.height) as usize * self.width as usize + index(u, self.width) as usize) * 4;
        [self.rgba[at], self.rgba[at + 1], self.rgba[at + 2], self.rgba[at + 3]]
    }
}

fn index(t: f32, n: u32) -> u32 {
    ((t.clamp(0.0, 1.0) * n as f32) as u32).min(n - 1)
}

type Texture = Option<Arc<SourceTexture>>;
/// (resolved asset, target edge) → its decode, computed once per key even under concurrency.
type DecodeMemo = HashMap<(ResolvedAsset, u32), Arc<OnceLock<Texture>>>;
/// data dirs → (target edge, path as given) → the loader's answer.
type PathMemo = HashMap<Vec<PathBuf>, HashMap<(u32, String), Texture>>;

static DECODED: LazyLock<Mutex<DecodeMemo>> = LazyLock::new(Default::default);
static BY_PATH: LazyLock<Mutex<PathMemo>> = LazyLock::new(Default::default);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn load_texture_scaled(rel: &str, world: &str, data_dirs: &[PathBuf], target: u32) -> Option<Arc<SourceTexture>> {
    if rel.trim().is_empty() {
        return None;
    }
    let target = target.max(1);
    let memo = !written_by_lod(rel, world);
    if memo && let Some(found) = lock(&BY_PATH).get(data_dirs).and_then(|by_rel| by_rel.get(&(target, rel.to_string()))) {
        return found.clone();
    }
    let texture = resolve_and_decode(rel, data_dirs, target);
    if !memo {
        return texture;
    }
    lock(&BY_PATH).entry(data_dirs.to_vec()).or_default().entry((target, rel.to_string())).or_insert(texture).clone()
}

pub fn clear_texture_cache() {
    lock(&DECODED).clear();
    lock(&BY_PATH).clear();
}

/// A LOD run may rewrite these files, so their path answer is never memoised.
fn written_by_lod(rel: &str, world: &str) -> bool {
    let lowered = rel.to_ascii_lowercase().replace('\\', "/");
    let p = lowered.trim_start_matches('/');
    let w = world.to_ascii_lowercase();
    let matches = |p: &str| {
        p.starts_with("lodsettings/")
            || p.starts_with("lodgen/")
            || ["textures/terrain/", "meshes/terrain/"].iter().any(|root| {
                p.strip_prefix(root)
                    .and_then(|rest| rest.strip_prefix(w.as_str()))
                    .and_then(|rest| rest.strip_prefix('/'))
                    .is_some_and(|rest| {
                        rest.starts_with("objects/") || rest.strip_prefix(w.as_str()).is_some_and(|tail| tail.starts_with('.'))
                    })
            })
    };
    matches(p) || matches(&format!("textures/{p}"))
}

fn resolve_and_decode(rel: &str, data_dirs: &[PathBuf], target: u32) -> Texture {
    let converted = rel.replace('\\', "/");
    let mut candidates = vec![rebuilt(&converted)];
    if !converted.to_ascii_lowercase().starts_with("textures/") {
        candidates.push(rebuilt(&format!("textures/{converted}")));
    }
    candidates.iter().find_map(|candidate| {
        let asset = asset_source::resolve(data_dirs, candidate)?;
        let cell = lock(&DECODED).entry((asset.clone(), target)).or_default().clone();
        cell.get_or_init(|| decode(data_dirs, &asset, target).map(Arc::new)).clone()
    })
}

fn rebuilt(path: &str) -> String {
    path.split('/').filter(|piece| !piece.is_empty()).collect::<PathBuf>().to_string_lossy().into_owned()
}

fn decode(data_dirs: &[PathBuf], asset: &ResolvedAsset, target: u32) -> Option<SourceTexture> {
    let bytes = asset_source::read(data_dirs, asset).ok()?;
    let probe = directxtex_native::read_dds_probe_bytes(&bytes).ok()?;
    let edge_ok = |n: u32| (1..=MAX_SOURCE_EDGE).contains(&n);
    if !edge_ok(probe.width) || !edge_ok(probe.height) {
        return None;
    }
    let image = directxtex_native::read_dds_rgba_image_bytes(&bytes).ok()?;
    let (width, height) = (image.width, image.height);
    if width == 0 || height == 0 || image.rgba.len() != width as usize * height as usize * 4 {
        return None;
    }
    let rgba = if directxtex_native::is_srgb_dxgi_format(image.dxgi_format) {
        image.rgba
    } else {
        directxtex_native::convert_srgb_texels_to_linear_unorm(width, height, &image.rgba).ok()?
    };
    Some(box_downscale(SourceTexture { width, height, rgba }, target))
}

fn box_downscale(texture: SourceTexture, target: u32) -> SourceTexture {
    let (sw, sh) = (texture.width as usize, texture.height as usize);
    let t = target.max(1) as usize;
    if sw <= t && sh <= t {
        return texture;
    }
    let (tw, th) = (t.min(sw), t.min(sh));
    let span = |o: usize, source: usize, out: usize| {
        let start = o * source / out;
        (start, ((o + 1) * source / out).max(start + 1).min(source))
    };
    let mut rgba = Vec::with_capacity(tw * th * 4);
    for oy in 0..th {
        let (y0, y1) = span(oy, sh, th);
        for ox in 0..tw {
            let (x0, x1) = span(ox, sw, tw);
            let mut sum = [0u64; 4];
            for y in y0..y1 {
                for texel in texture.rgba[(y * sw + x0) * 4..(y * sw + x1) * 4].chunks_exact(4) {
                    for (total, &byte) in sum.iter_mut().zip(texel) {
                        *total += u64::from(byte);
                    }
                }
            }
            let count = ((y1 - y0) * (x1 - x0)) as u64;
            rgba.extend(sum.map(|total| (total / count) as u8));
        }
    }
    SourceTexture { width: tw as u32, height: th as u32, rgba }
}

/// One cell's pixels inside a square buffer; north cells at the top.
struct Region {
    x0: usize,
    y0: usize,
    nu: usize,
    nv: usize,
}

impl Region {
    fn of(edge: usize, level: usize, column: usize, row: usize) -> Self {
        let image_row = level - 1 - row;
        let (x0, y0) = (column * edge / level, image_row * edge / level);
        Self { x0, y0, nu: (column + 1) * edge / level - x0, nv: (image_row + 1) * edge / level - y0 }
    }

    /// `(px, py, u, v)`: u = 0 at the west edge, v = 1 at the north (top) row.
    fn pixels(&self) -> impl Iterator<Item = (usize, usize, f32, f32)> + '_ {
        (0..self.nv).flat_map(move |j| {
            (0..self.nu).map(move |i| (self.x0 + i, self.y0 + j, i as f32 / self.nu as f32, 1.0 - j as f32 / self.nv as f32))
        })
    }
}

/// Taps and weight along one axis of a grid with `last + 1` posts.
fn axis(t: f32, last: u32) -> (usize, usize, f32) {
    let f = t.clamp(0.0, 1.0) * last as f32;
    let i0 = f.floor() as u32;
    (i0 as usize, (i0 + 1).min(last) as usize, f - i0 as f32)
}

fn layer_opacity(layer: &LayerTexture, u: f32, v: f32) -> Option<f32> {
    let qu = match layer.quadrant {
        0 | 2 => 2.0 * u,
        1 | 3 => 2.0 * (u - 0.5),
        _ => u,
    };
    let qv = match layer.quadrant {
        0 | 1 => 2.0 * v,
        2 | 3 => 2.0 * (v - 0.5),
        _ => v,
    };
    if !(0.0..=1.0).contains(&qu) || !(0.0..=1.0).contains(&qv) {
        return None;
    }
    let a = if layer.alpha.len() == ALPHA_POSTS * ALPHA_POSTS { quadrant_alpha(&layer.alpha, qu, qv) } else { 1.0 };
    if a <= 0.0 { None } else { Some(a) }
}

fn quadrant_alpha(alpha: &[f32], qu: f32, qv: f32) -> f32 {
    let (x0, x1, wx) = axis(qu, 16);
    let (y0, y1, wy) = axis(qv, 16);
    let at = |x: usize, y: usize| alpha[y * ALPHA_POSTS + x].clamp(0.0, 1.0);
    let top = at(x0, y0) * (1.0 - wx) + at(x1, y0) * wx;
    let bottom = at(x0, y1) * (1.0 - wx) + at(x1, y1) * wx;
    (top * (1.0 - wy) + bottom * wy).clamp(0.0, 1.0)
}

fn put(buffer: &mut [u8], edge: usize, px: usize, py: usize, texel: [u8; 4]) {
    let at = (py * edge + px) * 4;
    buffer[at..at + 4].copy_from_slice(&texel);
}

pub fn composite_quad_at(
    world: &WorldspaceInput,
    quad: &QuadDesc,
    settings: &LodSettings,
    paths: &LodPaths,
    diffuse_size: u32,
    normal_size: u32,
) -> anyhow::Result<CompositeTile> {
    let level = quad.quad_level.max(1);
    let cells = level as usize;
    let terrain = &settings.terrain;
    let (d, n) = (diffuse_size.max(1) as usize, normal_size.max(1) as usize);
    let cell_at = |c: usize, r: usize| world.cell(quad.x + c as i32, quad.y + r as i32);
    let grid = || (0..cells).flat_map(|r| (0..cells).map(move |c| (c, r)));
    let fallback = Arc::new(SourceTexture { width: 1, height: 1, rgba: FALLBACK_DIFFUSE.to_vec() });

    let mut diffuse = vec![0u8; d * d * 4];
    for (c, r) in grid() {
        let region = Region::of(d, cells, c, r);
        if region.nu == 0 || region.nv == 0 {
            continue;
        }
        let edge = region.nu.max(region.nv) as u32;
        let load = |rel: &str| load_texture_scaled(rel, &world.editor_id, &paths.data_dirs, edge);
        let base = load(&world.default_diffuse).unwrap_or_else(|| fallback.clone());
        let layers: Vec<(&LayerTexture, Arc<SourceTexture>)> = cell_at(c, r)
            .map(|cell| cell.layers.iter().map(|layer| (layer, load(&layer.diffuse).unwrap_or_else(|| base.clone()))).collect())
            .unwrap_or_default();
        for (px, py, u, v) in region.pixels() {
            // As the game draws LAND: opacities add up, and the quadrant's base fills what they leave.
            let quadrant = u8::from(u >= 0.5) + 2 * u8::from(v >= 0.5);
            let mut texel = base.sample(u, v);
            let mut blended = [0.0f32; 3];
            let mut covered = 0.0f32;
            for (layer, texture) in layers.iter().filter(|(layer, _)| layer.quadrant == quadrant) {
                let Some(a) = layer_opacity(layer, u, v) else { continue };
                let source = texture.sample(u, v);
                if layer.alpha.is_empty() {
                    texel = source;
                } else {
                    blended.iter_mut().zip(source).for_each(|(sum, value)| *sum += f32::from(value) * a);
                    covered += a;
                }
                texel[3] = 255;
            }
            for ch in 0..3 {
                texel[ch] = ((blended[ch] + f32::from(texel[ch]) * (1.0 - covered).max(0.0)) / covered.max(1.0)).round() as u8;
            }
            put(&mut diffuse, d, px, py, texel);
        }
    }
    adjust_colours(&mut diffuse, terrain);
    if terrain.vertex_color_intensity != 0.0 {
        for (c, r) in grid() {
            let Some(colours) = cell_at(c, r).map(|cell| &cell.vertex_colors).filter(|v| v.len() == POSTS * POSTS) else { continue };
            for (px, py, u, v) in Region::of(d, cells, c, r).pixels() {
                let at = (py * d + px) * 4;
                tint(&mut diffuse[at..at + 3], colours, u, v, terrain.vertex_color_intensity);
            }
        }
    }

    let rise = terrain.levels[lod_index(level)].normal_rise;
    let mut normal = vec![0u8; n * n * 4];
    for (c, r) in grid() {
        let heights = cell_at(c, r).map(|cell| &cell.heights).filter(|h| h.len() == POSTS * POSTS);
        for (px, py, u, v) in Region::of(n, cells, c, r).pixels() {
            let texel = heights.map_or(FLAT_MSN, |h| slope_normal(h, u, v));
            put(&mut normal, n, px, py, raise_normal(texel, rise));
        }
    }

    Ok(CompositeTile {
        width: d as u32,
        height: d as u32,
        normal_width: n as u32,
        normal_height: n as u32,
        diffuse_rgba: diffuse,
        normal_rgba: normal,
        warnings: Vec::new(),
    })
}

fn adjust_colours(diffuse: &mut [u8], terrain: &TerrainSettings) {
    let adjusts = terrain.brightness != 0.0 || (terrain.contrast - 1.0).abs() > EPS || terrain.gamma != [1.0; 3];
    if !adjusts {
        return;
    }
    for texel in diffuse.chunks_exact_mut(4) {
        for (byte, gamma) in texel.iter_mut().zip(terrain.gamma) {
            let x0 = f32::from(*byte) / 255.0;
            let x1 = (((x0 - 0.5) * terrain.contrast + 0.5) + terrain.brightness).clamp(0.0, 1.0);
            let x2 = if gamma > 0.0 && (gamma - 1.0).abs() > EPS { x1.powf(1.0 / gamma) } else { x1 };
            *byte = (x2.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
}

fn tint(rgb: &mut [u8], colours: &[[u8; 3]], u: f32, v: f32, intensity: f32) {
    let (x0, x1, wx) = axis(u, 32);
    let (y0, y1, wy) = axis(v, 32);
    let at = |x: usize, y: usize, ch: usize| f32::from(colours[y * POSTS + x][ch]);
    for (ch, byte) in rgb.iter_mut().enumerate() {
        let top = at(x0, y0, ch) * (1.0 - wx) + at(x1, y0, ch) * wx;
        let bottom = at(x0, y1, ch) * (1.0 - wx) + at(x1, y1, ch) * wx;
        let k = (top * (1.0 - wy) + bottom * wy) / 255.0;
        let b = f32::from(*byte) / 255.0;
        *byte = ((b * (1.0 - intensity) + (b * k) * intensity).clamp(0.0, 1.0) * 255.0).round() as u8;
    }
}

fn slope_normal(heights: &[f32], u: f32, v: f32) -> [u8; 4] {
    let post = |t: f32| (t.clamp(0.0, 1.0) * 32.0).round() as usize;
    let (pc, pr) = (post(u), post(v));
    let h = |col: usize, row: usize| heights[col + row * POSTS];
    let (cl, cr) = (pc.saturating_sub(1), (pc + 1).min(32));
    let (rd, ru) = (pr.saturating_sub(1), (pr + 1).min(32));
    let dzdx = (h(cr, pr) - h(cl, pr)) / ((cr - cl).max(1) * 128) as f32;
    let dzdy = (h(pc, ru) - h(pc, rd)) / ((ru - rd).max(1) * 128) as f32;
    let (nx, ny, nz) = (-dzdx, -dzdy, 1.0f32);
    let len = (nx * nx + ny * ny + nz * nz).sqrt().max(EPS);
    let enc = |c: f32| ((c / len * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0).round() as u8;
    [enc(nx), enc(nz), enc(ny), 255]
}

fn raise_normal(mut texel: [u8; 4], rise: f32) -> [u8; 4] {
    let unit = (rise - 1.0).abs() <= EPS;
    if !unit {
        for byte in &mut texel[..2] {
            *byte = ((f32::from(*byte) - 128.0) * rise + 128.0).clamp(0.0, 255.0).round() as u8;
        }
    }
    texel[3] = 255;
    texel
}

pub fn composite_quad(world: &WorldspaceInput, quad: &QuadDesc, settings: &LodSettings, paths: &LodPaths) -> anyhow::Result<CompositeTile> {
    let level = quad.quad_level.max(1);
    let terrain = &settings.terrain;
    let lvl = &terrain.levels[lod_index(level)];
    let has_layer =
        (0..level).any(|r| (0..level).any(|c| world.cell(quad.x + c, quad.y + r).is_some_and(|cell| !cell.layers.is_empty())));
    let size = |level_size: u32, default: Option<u32>| if has_layer { level_size } else { default.unwrap_or(level_size) };
    composite_quad_at(
        world,
        quad,
        settings,
        paths,
        size(lvl.diffuse_size, terrain.default_diffuse_size),
        size(lvl.normal_size, terrain.default_normal_size),
    )
}

pub fn write_tile_dds(tile: &CompositeTile, diffuse_path: &Path, msn_path: &Path, settings: &LodSettings, level: i32) -> anyhow::Result<()> {
    let lvl = &settings.terrain.levels[lod_index(level)];
    for path in [diffuse_path, msn_path] {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
    }
    directxtex_native::write_dds_rgba_image_srgb_payload_unorm_header(
        diffuse_path,
        tile.width,
        tile.height,
        &tile.diffuse_rgba,
        format_to_dxgi(&lvl.diffuse_format),
        lvl.diffuse_mipmap,
    )
    .map_err(|e| anyhow::anyhow!("diffuse encode failed: {e}"))?;
    directxtex_native::write_dds_rgba_image(
        msn_path,
        tile.normal_width.max(1),
        tile.normal_height.max(1),
        &tile.normal_rgba,
        format_to_dxgi(&lvl.normal_format),
        lvl.normal_mipmap,
    )
    .map_err(|e| anyhow::anyhow!("normal (_msn) encode failed: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptors::OutDesc;
    use crate::input::CellInput;

    fn layer(diffuse: &str, quadrant: u8, alpha: Vec<f32>) -> LayerTexture {
        LayerTexture { diffuse: diffuse.into(), normal: String::new(), quadrant, alpha }
    }

    fn cell(x: i32, y: i32, heights: Vec<f32>, vertex_colors: Vec<[u8; 3]>, layers: Vec<LayerTexture>) -> CellInput {
        CellInput { x, y, heights, vertex_colors, layers, hidden_quadrants: [false; 4], water_height: 0.0 }
    }

    fn quad(level: i32) -> QuadDesc {
        QuadDesc {
            z_order: 0,
            x: 0,
            y: 0,
            quad_level: level,
            quad_index: 0,
            quad_offset: 0.0,
            static_indices: Vec::new(),
            statics: Vec::new(),
            out_values: OutDesc::default(),
        }
    }

    fn paths(dir: &Path) -> LodPaths {
        LodPaths { data_dirs: vec![dir.to_path_buf()], output_dir: dir.to_path_buf(), source_data_dir: None }
    }

    fn write_rgba(path: &Path, w: u32, h: u32, rgba: &[u8]) {
        directxtex_native::write_dds_rgba_image(path, w, h, rgba, "R8G8B8A8_UNORM", false).unwrap();
    }

    fn texel(rgba: &[u8], edge: usize, x: usize, y: usize) -> [u8; 4] {
        rgba[(y * edge + x) * 4..][..4].try_into().unwrap()
    }

    #[test]
    fn a_base_layer_stays_in_its_quadrant() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("textures/landscape")).unwrap();
        write_rgba(&dir.path().join("textures/landscape/red.dds"), 1, 1, &[255, 0, 0, 255]);
        let world = WorldspaceInput::from_cells("W", vec![cell(0, 0, vec![0.0; 1089], Vec::new(), vec![layer("textures/landscape/red.dds", 0, Vec::new())])]);
        let mut settings = LodSettings::fo4_default();
        settings.terrain.vertex_color_intensity = 0.0;
        let tile = composite_quad(&world, &quad(4), &settings, &paths(dir.path())).unwrap();
        assert_eq!(texel(&tile.diffuse_rgba, 256, 16, 240), [255, 0, 0, 255]);
        assert_eq!(texel(&tile.diffuse_rgba, 256, 48, 240), FALLBACK_DIFFUSE);
        assert_eq!(texel(&tile.diffuse_rgba, 256, 16, 208), FALLBACK_DIFFUSE);
    }

    #[test]
    fn overlay_opacities_add_up_in_any_layer_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("textures/landscape")).unwrap();
        for (name, colour) in [("red", [255, 0, 0, 255]), ("green", [0, 255, 0, 255]), ("blue", [0, 0, 255, 255])] {
            write_rgba(&dir.path().join(format!("textures/landscape/{name}.dds")), 1, 1, &colour);
        }
        let mut settings = LodSettings::fo4_default();
        settings.terrain.vertex_color_intensity = 0.0;
        let texel_of = |green: f32, blue: f32, reverse: bool| {
            let mut layers = vec![
                layer("textures/landscape/red.dds", 0, Vec::new()),
                layer("textures/landscape/green.dds", 0, vec![green; 289]),
                layer("textures/landscape/blue.dds", 0, vec![blue; 289]),
            ];
            if reverse {
                layers.reverse();
            }
            let world = WorldspaceInput::from_cells("W", vec![cell(0, 0, vec![0.0; 1089], Vec::new(), layers)]);
            let tile = composite_quad(&world, &quad(4), &settings, &paths(dir.path())).unwrap();
            texel(&tile.diffuse_rgba, 256, 16, 240)
        };
        for reverse in [false, true] {
            assert_eq!(texel_of(0.25, 0.5, reverse), [64, 64, 128, 255]);
            assert_eq!(texel_of(1.0, 1.0, reverse), [0, 128, 128, 255], "an overfull sum stays in range");
        }
    }

    #[test]
    fn quadrant_alpha_is_bilinear() {
        let mut alpha = vec![0.0; 289];
        for row in 0..17 {
            alpha[row * 17 + 1] = 1.0;
        }
        let a = layer_opacity(&layer("x.dds", 0, alpha), 0.015625, 0.0).unwrap();
        assert!((a - 0.5).abs() < 0.001, "{a}");
    }

    #[test]
    fn diffuse_is_written_as_srgb_and_the_msn_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = LodSettings::fo4_default();
        settings.terrain.levels[0].diffuse_format = Format::Bc3;
        settings.terrain.levels[0].normal_format = Format::Bc3;
        let tile = CompositeTile {
            width: 4,
            height: 4,
            normal_width: 4,
            normal_height: 4,
            diffuse_rgba: [55, 13, 4, 255].repeat(16),
            normal_rgba: FLAT_MSN.repeat(16),
            warnings: Vec::new(),
        };
        let (diffuse, msn) = (dir.path().join("d.dds"), dir.path().join("d_msn.dds"));
        write_tile_dds(&tile, &diffuse, &msn, &settings, 4).unwrap();
        let d = directxtex_native::read_dds_rgba_image(&diffuse).unwrap();
        let n = directxtex_native::read_dds_rgba_image(&msn).unwrap();
        assert_eq!((d.dxgi_format, n.dxgi_format), (77, 77));
        assert!((115..=140).contains(&d.rgba[0]) && (50..=80).contains(&d.rgba[1]), "{:?}", &d.rgba[..4]);
        assert!((110..=145).contains(&n.rgba[0]) && n.rgba[1] >= 240, "{:?}", &n.rgba[..4]);
    }

    #[test]
    fn files_a_lod_run_writes_bypass_the_path_memo() {
        for rel in [
            r"Textures\Terrain\APPALACHIA\APPALACHIA.4.0.0.dds",
            "terrain/appalachia/appalachia.16.-110.-13_msn.dds",
            "textures/terrain/Appalachia/Objects/hybrid/notalphatested/page0.dds",
            "meshes/terrain/appalachia/appalachia.4.0.0.btr",
            "LODSettings/APPALACHIA.lod",
        ] {
            assert!(written_by_lod(rel, "APPALACHIA"), "{rel}");
        }
        for rel in [
            r"terrain\appalachia\LWhiteSpringSandTrap01_d.dds",
            "textures/terrain/appalachia/appalachiagrass_d.dds",
            "terrain/commonwealth/commonwealth.4.0.0.dds",
            "landscape/ground/dirt01_d.dds",
        ] {
            assert!(!written_by_lod(rel, "APPALACHIA"), "{rel}");
        }
    }

    #[test]
    fn box_downscale_averages_blocks_without_upscaling() {
        let texture = |w: u32, h: u32, rgba: Vec<u8>| SourceTexture { width: w, height: h, rgba };
        let small = box_downscale(texture(2, 1, vec![10, 20, 30, 40, 11, 21, 31, 41]), 4);
        assert_eq!((small.width, small.height, small.rgba.len()), (2, 1, 8));
        let quarter = box_downscale(texture(2, 2, [[0, 0, 0, 255], [1, 2, 3, 255], [2, 4, 6, 255], [3, 6, 9, 255]].concat()), 1);
        assert_eq!(quarter.rgba, [1, 3, 4, 255]);
        let wide = || texture(1024, 512, vec![0; 1024 * 512 * 4]);
        assert_eq!([64, 600].map(|t| { let s = box_downscale(wide(), t); (s.width, s.height) }), [(64, 64), (600, 512)]);
    }
}
