use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::asset_source::{self, ResolvedAsset};
use crate::atlas::binpacker::{BinBlock, BinPacker};
use crate::input::StaticDesc;
use crate::progress::{Progress, QuadCtx};
use crate::settings::Format;

#[derive(Clone, Debug, PartialEq)]
pub struct AtlasMapRow {
    pub source: String,
    pub tile_w: u32,
    pub tile_h: u32,
    pub x: u32,
    pub y: u32,
    pub atlas: String,
    pub atlas_w: u32,
    pub atlas_h: u32,
}

pub fn write_atlas_map(path: &Path, rows: &[AtlasMapRow]) -> anyhow::Result<()> {
    let text: String = rows
        .iter()
        .map(|r| format!("{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n", r.source, r.tile_w, r.tile_h, r.x, r.y, r.atlas, r.atlas_w, r.atlas_h))
        .collect();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, text)?;
    Ok(())
}

pub fn parse_atlas_map(text: &str) -> Vec<AtlasMapRow> {
    let mut pieces: Vec<&str> = text.split('\n').collect();
    let unterminated = pieces.pop().filter(|piece| !piece.is_empty());
    pieces.into_iter().map(|line| line.strip_suffix('\r').unwrap_or(line)).chain(unterminated).filter_map(parse_map_row).collect()
}

fn parse_map_row(line: &str) -> Option<AtlasMapRow> {
    let fields: Vec<&str> = line.split('\t').collect();
    let &[source, tile_w, tile_h, x, y, atlas, atlas_w, atlas_h] = fields.as_slice() else {
        return None;
    };
    // `u32::from_str` takes exactly an optional `+` and one or more digits, bounded by u32::MAX.
    let n = |field: &str| field.parse::<u32>().ok();
    Some(AtlasMapRow {
        source: source.to_string(),
        tile_w: n(tile_w)?,
        tile_h: n(tile_h)?,
        x: n(x)?,
        y: n(y)?,
        atlas: atlas.to_string(),
        atlas_w: n(atlas_w)?,
        atlas_h: n(atlas_h)?,
    })
}

#[derive(Clone, Debug)]
pub struct AtlasRect {
    pub pos_u: f32,
    pub pos_v: f32,
    pub scale_u: f32,
    pub scale_v: f32,
    pub min_u: f32,
    pub max_u: f32,
    pub min_v: f32,
    pub max_v: f32,
    pub texture_scale_u: f32,
    pub texture_scale_v: f32,
    pub hd_texture: bool,
    pub atlas_diffuse: String,
    pub atlas_normal: String,
    pub atlas_specular: String,
}

impl AtlasRect {
    #[allow(clippy::too_many_arguments)]
    pub fn from_map_row(tile_w: u32, tile_h: u32, pos_x: u32, pos_y: u32, atlas_w: u32, atlas_h: u32, atlas_diffuse: &str, hd: bool) -> Self {
        let (a, b) = (atlas_w as f32, atlas_h as f32);
        let (texture_scale_u, texture_scale_v) = (tile_w as f32 / a, tile_h as f32 / b);
        let (min_u, min_v) = (1.0 / (a * 2.0), 1.0 / (b * 2.0));
        let stem = before_last_dds(atlas_diffuse);
        Self {
            pos_u: pos_x as f32 / a,
            pos_v: pos_y as f32 / b,
            scale_u: 1.0,
            scale_v: 1.0,
            min_u,
            max_u: texture_scale_u - min_u,
            min_v,
            max_v: texture_scale_v - min_v,
            texture_scale_u,
            texture_scale_v,
            hd_texture: hd,
            atlas_diffuse: atlas_diffuse.to_string(),
            atlas_normal: format!("{stem}_n.dds"),
            atlas_specular: format!("{stem}_s.dds"),
        }
    }

    pub fn uv_atlas(&self, u: f32, v: f32) -> (f32, f32) {
        (
            (u * self.texture_scale_u).clamp(self.min_u, self.max_u) + self.pos_u,
            (v * self.texture_scale_v).clamp(self.min_v, self.max_v) + self.pos_v,
        )
    }
}

/// The text before the last `.dds` (any case), or all of it.
fn before_last_dds(s: &str) -> &str {
    s.to_ascii_lowercase().rfind(".dds").map_or(s, |at| &s[..at])
}

#[derive(Default)]
pub struct AtlasList {
    entries: indexmap::IndexMap<String, AtlasRect>,
}

impl AtlasList {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn contains(&self, key: &str) -> bool {
        self.entries.contains_key(&key.to_lowercase())
    }

    pub fn get(&self, key: &str) -> Option<&AtlasRect> {
        self.entries.get(&key.to_lowercase())
    }

    pub fn insert(&mut self, key: String, rect: AtlasRect) {
        self.entries.insert(key.to_lowercase(), rect);
    }

    pub fn insert_key(&mut self, key: String, rect: AtlasRect) {
        self.insert(key, rect);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &AtlasRect)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v))
    }
}

pub struct AtlasResult {
    pub map_path: PathBuf,
    pub diffuse: PathBuf,
    pub normal: PathBuf,
    pub specular: PathBuf,
    pub atlas_size: (u32, u32),
    pub uv: HashMap<String, AtlasRect>,
    pub list: AtlasList,
    pub dds_written: u32,
}

pub(crate) fn blit_rgba(src: &[u8], sw: u32, sh: u32, dst: &mut [u8], atlas_w: u32, ox: u32, oy: u32) {
    let row = sw as usize * 4;
    for r in 0..sh as usize {
        let from = r * row;
        let to = ((oy as usize + r) * atlas_w as usize + ox as usize) * 4;
        if let (Some(source), Some(target)) = (src.get(from..from + row), dst.get_mut(to..to + row)) {
            target.copy_from_slice(source);
        }
    }
}

pub(crate) fn data_relative_path(abs: &Path) -> String {
    let text = abs.to_string_lossy().replace('/', "\\");
    match text.to_ascii_lowercase().find("textures\\") {
        Some(at) => text[at..].to_string(),
        None => abs.file_name().map_or_else(|| "unknown.dds".to_string(), |name| name.to_string_lossy().into_owned()),
    }
}

pub(crate) fn flat_normal_rgba(w: u32, h: u32) -> Vec<u8> {
    [128, 128, 255, 255].repeat(w as usize * h as usize)
}

pub(crate) fn neutral_specular_rgba(w: u32, h: u32) -> Vec<u8> {
    [0, 0, 0, 255].repeat(w as usize * h as usize)
}

pub(crate) fn format_to_str(f: &Format) -> &'static str {
    crate::terrain::textures::format_to_dxgi(f)
}

pub(crate) fn maybe_resize_rgba(img: directxtex_native::DdsRgbaImage, dw: u32, dh: u32) -> Vec<u8> {
    if (img.width, img.height) == (dw, dh) { img.rgba } else { resize_rgba(&img.rgba, img.width, img.height, dw, dh) }
}

pub(crate) fn next_pow2(n: u32) -> u32 {
    n.max(1).next_power_of_two()
}

pub(crate) fn resize_rgba(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    if (sw, sh) == (dw, dh) {
        return src.to_vec();
    }
    if sw > 0 && sh > 0 && dw > 0 && dh > 0 && src.len() >= sw as usize * sh as usize * 4 {
        match cubic_resize(src, sw as usize, sh as usize, dw as usize, dh as usize) {
            Ok(rgba) => return rgba,
            Err(e) => eprintln!("[lodgen atlas] cubic resize {sw}x{sh} -> {dw}x{dh} failed, using nearest: {e}"),
        }
    }
    let mut out = vec![0u8; dw as usize * dh as usize * 4];
    let (rx, ry) = (sw as f32 / dw as f32, sh as f32 / dh as f32);
    for dy in 0..dh as usize {
        let sy = (dy as f32 * ry) as usize;
        for dx in 0..dw as usize {
            let sx = (dx as f32 * rx) as usize;
            let from = (sy * sw as usize + sx) * 4;
            if let Some(texel) = src.get(from..from + 4) {
                let to = (dy * dw as usize + dx) * 4;
                out[to..to + 4].copy_from_slice(texel);
            }
        }
    }
    out
}

fn cubic_resize(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Result<Vec<u8>, String> {
    use directxtex_native::{CP_FLAGS, DXGI_FORMAT, ScratchImage, TEX_FILTER_FLAGS};
    let mut scratch = ScratchImage::default();
    scratch
        .initialize_2d(DXGI_FORMAT::DXGI_FORMAT_R8G8B8A8_UNORM, sw, sh, 1, 1, CP_FLAGS::CP_FLAGS_NONE)
        .map_err(|e| e.to_string())?;
    let pitch = scratch.image(0, 0, 0).ok_or("source image missing")?.row_pitch;
    let row = sw * 4;
    let pixels = scratch.pixels_mut();
    for r in 0..sh {
        pixels.get_mut(r * pitch..r * pitch + row).ok_or("source image too small")?.copy_from_slice(&src[r * row..(r + 1) * row]);
    }
    let resized = scratch
        .resize(dw, dh, TEX_FILTER_FLAGS::TEX_FILTER_CUBIC | TEX_FILTER_FLAGS::TEX_FILTER_FORCE_NON_WIC)
        .map_err(|e| e.to_string())?;
    let pitch = resized.image(0, 0, 0).ok_or("resized image missing")?.row_pitch;
    let (row, pixels) = (dw * 4, resized.pixels());
    let mut out = Vec::with_capacity(row * dh);
    for r in 0..dh {
        out.extend_from_slice(pixels.get(r * pitch..r * pitch + row).ok_or("resized image too small")?);
    }
    Ok(out)
}

pub(crate) fn sibling_dds(path: &Path, suffix: &str) -> PathBuf {
    let stem = path.file_stem().map_or_else(|| "atlas".into(), |stem| stem.to_string_lossy());
    path.parent().unwrap_or(Path::new(".")).join(format!("{stem}{suffix}.dds"))
}

pub(crate) fn write_atlas_dds(path: &Path, width: u32, height: u32, rgba: &[u8], format: &str, mip_flooding: bool) -> Result<(), String> {
    write_with_flooding(
        path,
        width,
        height,
        rgba,
        format,
        mip_flooding,
        directxtex_native::write_dds_rgba_image,
        directxtex_native::write_dds_rgba_image_mip_flooded,
        "native mip flooding",
    )
}

pub(crate) fn write_linear_diffuse_atlas_dds(
    path: &Path,
    width: u32,
    height: u32,
    rgba: &[u8],
    format: &str,
    mip_flooding: bool,
) -> Result<(), String> {
    write_with_flooding(
        path,
        width,
        height,
        rgba,
        format,
        mip_flooding,
        directxtex_native::write_dds_rgba_image_srgb_payload_unorm_header,
        directxtex_native::write_dds_rgba_image_mip_flooded_srgb_payload_unorm_header,
        "native diffuse mip flooding",
    )
}

type PlainWriter = fn(&Path, u32, u32, &[u8], &str, bool) -> Result<(), String>;
type FloodedWriter = fn(&Path, u32, u32, &[u8], &str) -> Result<(), String>;

#[allow(clippy::too_many_arguments)]
fn write_with_flooding(
    path: &Path,
    width: u32,
    height: u32,
    rgba: &[u8],
    format: &str,
    mip_flooding: bool,
    plain: PlainWriter,
    flooded: FloodedWriter,
    what: &str,
) -> Result<(), String> {
    if !mip_flooding {
        return plain(path, width, height, rgba, format, true);
    }
    let Err(first) = flooded(path, width, height, rgba, format) else {
        return Ok(());
    };
    let mut dilated = rgba.to_vec();
    dilate_transparent_rgb(width, height, &mut dilated);
    plain(path, width, height, &dilated, format, true)
        .map_err(|second| format!("{what} failed: {first}; infinite dilation fallback failed: {second}"))
}

/// Gives every alpha-0 texel the RGB of its nearest visible texel (breadth first over the 8-neighbourhood).
pub(crate) fn dilate_transparent_rgb(width: u32, height: u32, rgba: &mut [u8]) -> bool {
    let (w, h) = (width as usize, height as usize);
    let count = width as u64 * height as u64;
    if w == 0 || h == 0 || count > u64::from(u32::MAX) || rgba.len() as u64 != count * 4 {
        return false;
    }
    let hidden: Vec<bool> = rgba.chunks_exact(4).map(|texel| texel[3] == 0).collect();
    if !hidden.contains(&true) || !hidden.contains(&false) {
        return false;
    }
    let neighbours = |i: usize| {
        let (x, y) = (i % w, i / w);
        (y.saturating_sub(1)..=(y + 1).min(h - 1)).flat_map(move |ny| (x.saturating_sub(1)..=(x + 1).min(w - 1)).map(move |nx| ny * w + nx))
    };
    let mut seen = vec![false; hidden.len()];
    let mut queue = Vec::new();
    for i in (0..hidden.len()).filter(|&i| hidden[i]) {
        for j in neighbours(i) {
            if !hidden[j] && !seen[j] {
                seen[j] = true;
                queue.push(j);
            }
        }
    }
    let mut next = 0;
    while let Some(&parent) = queue.get(next) {
        next += 1;
        for j in neighbours(parent) {
            if hidden[j] && !seen[j] {
                seen[j] = true;
                rgba.copy_within(parent * 4..parent * 4 + 3, j * 4);
                queue.push(j);
            }
        }
    }
    true
}

pub fn strip_normalize_texture_path(s: &str) -> String {
    const ROOTS: [&str; 9] =
        ["textures\\", "materials\\", "meshes\\", "sounds\\", "interface\\", "strings\\", "shadersfx\\", "lodsettings\\", "vis\\"];
    let mut path = s.replace('/', "\\");
    if path.to_ascii_lowercase().starts_with("data\\") {
        path.drain(..5);
    }
    let lower = path.to_ascii_lowercase();
    if !ROOTS.iter().any(|root| lower.starts_with(root)) && path.contains('\\') {
        path.insert_str(0, "Textures\\");
    }
    path
}

fn report(progress: &mut Option<&mut dyn Progress>, msg: &str, frac: f32) {
    if let Some(sink) = progress {
        sink.report(msg, frac);
    }
}

fn empty_result() -> AtlasResult {
    AtlasResult {
        map_path: PathBuf::new(),
        diffuse: PathBuf::new(),
        normal: PathBuf::new(),
        specular: PathBuf::new(),
        atlas_size: (0, 0),
        uv: HashMap::new(),
        list: AtlasList::new(),
        dds_written: 0,
    }
}

pub fn build_object_atlas(refs: &[StaticDesc], ctx: &QuadCtx<'_>) -> anyhow::Result<AtlasResult> {
    build_object_atlas_with_progress(refs, ctx, None)
}

/// A tile to atlas: the diffuse asset and its specular scale (strength, smoothness).
type TileSource = (ResolvedAsset, (f32, f32));

pub fn build_object_atlas_with_progress(
    refs: &[StaticDesc],
    ctx: &QuadCtx<'_>,
    mut progress: Option<&mut dyn Progress>,
) -> anyhow::Result<AtlasResult> {
    let n = refs.len();
    report(&mut progress, &format!("object atlas: scanning {n} refs"), 0.0);
    let mut job_of = HashMap::new();
    let mut jobs: Vec<&StaticDesc> = Vec::new();
    let ref_job: Vec<usize> = refs
        .iter()
        .map(|r| {
            *job_of.entry(scan_key(r)).or_insert_with(|| {
                jobs.push(r);
                jobs.len() - 1
            })
        })
        .collect();
    let workers = crate::driver::effective_worker_count(ctx.settings.global.workers);
    if n > 0 {
        report(&mut progress, &format!("object atlas: scan jobs unique={} workers={workers}", jobs.len()), 0.0);
    }
    let scan = |stat: &&StaticDesc| scan_ref(stat, ctx);
    let parallel = (workers > 1 && jobs.len() >= 2)
        .then(|| mk_core::worker_pool::install(Some(workers), || jobs.par_iter().map(scan).collect::<Vec<_>>()).ok())
        .flatten();
    let scans = parallel.unwrap_or_else(|| jobs.iter().map(scan).collect());

    let every = (n / 20).max(1);
    let mut seen = HashSet::new();
    let mut tiles: Vec<TileSource> = Vec::new();
    for (i, &job) in ref_job.iter().enumerate() {
        for candidate in &scans[job] {
            if seen.insert(candidate.key.as_str())
                && let Some(asset) = &candidate.asset
            {
                tiles.push((asset.clone(), candidate.specular));
            }
        }
        let d = i + 1;
        if d == n || d % every == 0 {
            let msg = format!("object atlas: scanned {d}/{n} refs, {} texture tiles, cache={} hits={}", tiles.len(), jobs.len(), n - jobs.len());
            report(&mut progress, &msg, d as f32 / n.max(1) as f32 * 0.45);
        }
    }
    if tiles.is_empty() {
        report(&mut progress, "object atlas: no valid texture tiles", 1.0);
        return Ok(empty_result());
    }
    let atlas_path = ctx.paths.output_dir.join(crate::naming::object_atlas(&ctx.world.editor_id).replace('\\', "/"));
    let objects = &ctx.settings.objects;
    build_atlas(
        &tiles,
        Some(&ctx.paths.data_dirs),
        &atlas_path,
        &atlas_path.with_extension("txt"),
        (objects.atlas_size, objects.max_tile_size),
        [format_to_str(&objects.diffuse_format), format_to_str(&objects.normal_format), format_to_str(&objects.specular_format)],
        objects.atlas_mip_flooding,
        &mut progress,
    )
}

type ScanKey<'a> = (&'a [Option<String>; 4], &'a str, u32, bool, bool, &'a BTreeMap<String, String>);

fn scan_key(r: &StaticDesc) -> ScanKey<'_> {
    (&r.lod_models, &r.material_name, r.base_flags, r.is_billboard, r.is_grass, &r.material_swap)
}

/// A texture a ref's models name: `asset` is None when it must never be atlased (out of UV tolerance, unresolved).
struct Candidate {
    key: String,
    asset: Option<ResolvedAsset>,
    specular: (f32, f32),
}

fn scan_ref(stat: &StaticDesc, ctx: &QuadCtx<'_>) -> Vec<Candidate> {
    let range = ctx.settings.objects.uv_range;
    let (lo, hi) = (0.0 - (range - 1.0), 1.0 + (range - 1.0));
    let mut scan = Scan { dirs: &ctx.paths.data_dirs, materials: HashSet::new(), keys: HashSet::new(), out: Vec::new() };
    for index in 0..3 {
        let Ok(shapes) = crate::objects::parse_nif::parse_nif_unretained(stat, index, ctx) else { continue };
        for shape in &shapes {
            let in_tolerance = shape.geometry.uvcoords.iter().all(|&[u, v]| lo <= u && u <= hi && lo <= v && v <= hi);
            if in_tolerance {
                for material in &shape.source_materials {
                    scan.lod_material(material);
                }
            }
            let diffuse = &shape.textures[0];
            if diffuse.is_empty() || !diffuse.to_lowercase().contains(".dds") {
                continue;
            }
            scan.texture(diffuse, in_tolerance.then_some((shape.specular_strength, shape.smoothness)));
        }
    }
    for replacement in stat.material_swap.values() {
        scan.lod_material(replacement);
    }
    scan.out
}

struct Scan<'a> {
    dirs: &'a [PathBuf],
    materials: HashSet<String>,
    keys: HashSet<String>,
    out: Vec<Candidate>,
}

impl Scan<'_> {
    /// `specular` None: the shape is out of UV tolerance, so the key is claimed without an asset.
    fn texture(&mut self, texture: &str, specular: Option<(f32, f32)>) {
        let normalized = strip_normalize_texture_path(texture);
        let key = normalized.to_lowercase();
        if !self.keys.insert(key.clone()) {
            return;
        }
        let (asset, specular) = match specular {
            Some(pair) => (resolve_texture(self.dirs, &normalized), pair),
            None => (None, (1.0, 1.0)),
        };
        self.out.push(Candidate { key, asset, specular });
    }

    fn lod_material(&mut self, material: &str) {
        let Some(path) = lod_material_path(material) else { return };
        if !self.materials.insert(path.clone()) {
            return;
        }
        let Some(bgsm) = asset_source::resolve(self.dirs, &format!("Materials/{}", path.replace('\\', "/")))
            .and_then(|asset| asset_source::read(self.dirs, &asset).ok())
            .and_then(|bytes| materials_native::bgsm::parse(&bytes).ok())
        else {
            return;
        };
        let diffuse = bgsm.DiffuseTexture.trim_end_matches('\0').trim();
        if !diffuse.is_empty() {
            self.texture(diffuse, Some(crate::objects::parse_nif::bgsm_specular_pair(&bgsm)));
        }
    }
}

/// `lod\…\*.bgsm` relative to `Materials\`, lowercase, or None for any other material.
fn lod_material_path(material: &str) -> Option<String> {
    let path = material.trim_end_matches('\0').trim().replace('/', "\\");
    let path = path.to_ascii_lowercase().rfind("data\\").map_or(&path[..], |at| &path[at + 5..]).to_lowercase();
    let path = path.strip_prefix("materials\\").unwrap_or(&path);
    (path.starts_with("lod\\") && path.ends_with(".bgsm")).then(|| path.to_string())
}

fn resolve_texture(dirs: &[PathBuf], texture: &str) -> Option<ResolvedAsset> {
    asset_source::resolve(dirs, &strip_normalize_texture_path(texture).replace('\\', "/"))
}

#[allow(clippy::too_many_arguments)]
pub fn build_atlas_from_tiles(
    diffuse_tile_paths: &[PathBuf],
    atlas_diffuse_path: &Path,
    atlas_map_path: &Path,
    atlas_size: u32,
    max_tile_size: u32,
    format_diffuse: &str,
    format_normal: &str,
    format_specular: &str,
) -> anyhow::Result<AtlasResult> {
    let tiles: Vec<TileSource> =
        diffuse_tile_paths.iter().map(|p| (ResolvedAsset::loose(data_relative_path(p), p.clone()), (1.0, 1.0))).collect();
    build_atlas(
        &tiles,
        None,
        atlas_diffuse_path,
        atlas_map_path,
        (atlas_size, max_tile_size),
        [format_diffuse, format_normal, format_specular],
        false,
        &mut None,
    )
}

/// A tile as packed: its diffuse at the packed size and the siblings its other planes come from.
struct LoadedTile {
    w: u32,
    h: u32,
    diffuse: Vec<u8>,
    diffuse_rel: String,
    normal: Option<ResolvedAsset>,
    specular: Option<ResolvedAsset>,
    specular_scale: (f32, f32),
}

/// Without data dirs every asset is a loose file read directly.
fn read_asset(asset: &ResolvedAsset, dirs: Option<&[PathBuf]>) -> Option<Vec<u8>> {
    match dirs {
        Some(dirs) => asset_source::read(dirs, asset).ok(),
        None => source_vfs::read(asset.loose_path()?).ok(),
    }
}

fn decode_asset(asset: &ResolvedAsset, dirs: Option<&[PathBuf]>) -> Option<directxtex_native::DdsRgbaImage> {
    directxtex_native::read_dds_rgba_image_bytes(&read_asset(asset, dirs)?).ok()
}

fn load_tile(asset: &ResolvedAsset, specular_scale: (f32, f32), dirs: Option<&[PathBuf]>, (atlas_size, max_tile): (u32, u32)) -> Option<LoadedTile> {
    let image = decode_asset(asset, dirs)?;
    if image.width > atlas_size || image.height > atlas_size {
        return None;
    }
    let (w, h) = (image.width.min(max_tile), image.height.min(max_tile));
    Some(LoadedTile {
        w,
        h,
        diffuse: maybe_resize_rgba(image, w, h),
        diffuse_rel: asset.logical_path().replace('/', "\\"),
        normal: sibling_asset(asset, "_n.dds", dirs),
        specular: sibling_asset(asset, "_s.dds", dirs),
        specular_scale,
    })
}

/// The lowercased file name with `_d.dds` (else `.dds`) replaced by `suffix`.
fn sibling_name(name: &str, suffix: &str) -> Option<String> {
    let lower = name.to_lowercase();
    lower.strip_suffix("_d.dds").or_else(|| lower.strip_suffix(".dds")).map(|stem| format!("{stem}{suffix}"))
}

fn sibling_asset(asset: &ResolvedAsset, suffix: &str, dirs: Option<&[PathBuf]>) -> Option<ResolvedAsset> {
    match dirs {
        Some(dirs) => {
            let logical = asset.logical_path();
            let (parent, name) = logical.rsplit_once('/').unwrap_or(("", logical));
            let name = sibling_name(name, suffix)?;
            asset_source::resolve(dirs, &if parent.is_empty() { name } else { format!("{parent}/{name}") })
        }
        None => {
            let path = asset.loose_path()?;
            let sibling = path.with_file_name(sibling_name(&path.file_name()?.to_string_lossy(), suffix)?);
            source_vfs::is_file(&sibling).then(|| ResolvedAsset::loose(data_relative_path(&sibling), sibling))
        }
    }
}

fn sibling_plane(tile: &LoadedTile, sibling: Option<&ResolvedAsset>, dirs: Option<&[PathBuf]>, missing: fn(u32, u32) -> Vec<u8>) -> Vec<u8> {
    sibling
        .and_then(|asset| decode_asset(asset, dirs))
        .map_or_else(|| missing(tile.w, tile.h), |image| maybe_resize_rgba(image, tile.w, tile.h))
}

fn normal_plane(tile: &LoadedTile, dirs: Option<&[PathBuf]>) -> Vec<u8> {
    sibling_plane(tile, tile.normal.as_ref(), dirs, flat_normal_rgba)
}

fn specular_plane(tile: &LoadedTile, dirs: Option<&[PathBuf]>) -> Vec<u8> {
    let mut rgba = sibling_plane(tile, tile.specular.as_ref(), dirs, neutral_specular_rgba);
    scale_specular(&mut rgba, tile.specular_scale);
    rgba
}

fn scale_specular(rgba: &mut [u8], (strength, smoothness): (f32, f32)) {
    if (strength, smoothness) == (1.0, 1.0) {
        return;
    }
    for texel in rgba.chunks_exact_mut(4) {
        texel[0] = (f32::from(texel[0]) * strength).round().clamp(0.0, 255.0) as u8;
        texel[1] = (f32::from(texel[1]) * smoothness).round().clamp(0.0, 255.0) as u8;
    }
}

fn blocks_of(loaded: &[LoadedTile]) -> Vec<BinBlock> {
    loaded.iter().enumerate().map(|(index, t)| BinBlock { index, w: t.w, h: t.h, x: 0, y: 0, fit: false }).collect()
}

/// Packs the tiles into an `atlas_size` square, dropping the smallest until all fit; the blocks come back in
/// packer order, all placed.
fn pack(loaded: &mut Vec<LoadedTile>, atlas_size: u32) -> Vec<BinBlock> {
    let packer = BinPacker::new(atlas_size, atlas_size);
    let mut blocks = blocks_of(loaded);
    if blocks.len() >= 2 && !packer.fit(&mut blocks) {
        // Placement is greedy in sorted order and dropping always takes the last sorted block, so dropping one at
        // a time until all fit keeps exactly the sorted blocks before the first one that failed.
        let keep = blocks.iter().position(|b| !b.fit).unwrap_or(blocks.len()).max(1);
        let mut kept = vec![false; loaded.len()];
        for block in &blocks[..keep] {
            kept[block.index] = true;
        }
        let mut kept = kept.into_iter();
        loaded.retain(|_| kept.next().unwrap_or(false));
        blocks = blocks_of(loaded);
    }
    if !packer.fit(&mut blocks) {
        for block in blocks.iter_mut().filter(|b| !b.fit) {
            (block.x, block.y, block.fit) = (0, 0, true);
        }
    }
    blocks
}

#[allow(clippy::too_many_arguments)]
fn build_atlas(
    tiles: &[TileSource],
    dirs: Option<&[PathBuf]>,
    atlas_path: &Path,
    map_path: &Path,
    sizes: (u32, u32),
    formats: [&str; 3],
    mip_flooding: bool,
    progress: &mut Option<&mut dyn Progress>,
) -> anyhow::Result<AtlasResult> {
    let m = tiles.len();
    report(progress, &format!("object atlas: loading {m} texture tiles"), 0.45);
    let every = (m / 20).max(1);
    let mut loaded = Vec::new();
    for (i, (asset, specular_scale)) in tiles.iter().enumerate() {
        let Some(tile) = load_tile(asset, *specular_scale, dirs, sizes) else { continue };
        loaded.push(tile);
        let d = i + 1;
        if d == m || d % every == 0 {
            report(progress, &format!("object atlas: loaded {d}/{m} texture tiles, {} usable", loaded.len()), 0.45 + d as f32 / m.max(1) as f32 * 0.35);
        }
    }
    let mut result = AtlasResult {
        map_path: map_path.to_path_buf(),
        diffuse: atlas_path.to_path_buf(),
        normal: sibling_dds(atlas_path, "_n"),
        specular: sibling_dds(atlas_path, "_s"),
        ..empty_result()
    };
    if loaded.is_empty() {
        report(progress, "object atlas: no loadable texture tiles", 1.0);
        return Ok(result);
    }

    report(progress, &format!("object atlas: packing {} usable texture tiles", loaded.len()), 0.82);
    let blocks = pack(&mut loaded, sizes.0);
    let (ew, eh) = blocks.iter().fold((0, 0), |(w, h), b| (w.max(b.x + b.w), h.max(b.y + b.h)));
    let (aw, ah) = (next_pow2(ew.max(1)), next_pow2(eh.max(1)));
    report(progress, &format!("object atlas: composing {aw}x{ah} atlas"), 0.9);

    let atlas_column = data_relative_path(atlas_path);
    let mut rows = Vec::with_capacity(blocks.len());
    for block in &blocks {
        let tile = &loaded[block.index];
        let source = match &tile.normal {
            Some(normal) => format!("{},{}", tile.diffuse_rel, normal.logical_path().replace('/', "\\")),
            None => tile.diffuse_rel.clone(),
        };
        let rect = AtlasRect::from_map_row(tile.w, tile.h, block.x, block.y, aw, ah, &atlas_column, false);
        let key = source.to_lowercase();
        result.uv.insert(key.clone(), rect.clone());
        result.list.insert(key, rect);
        rows.push(AtlasMapRow { source, tile_w: tile.w, tile_h: tile.h, x: block.x, y: block.y, atlas: atlas_column.clone(), atlas_w: aw, atlas_h: ah });
    }

    if let Some(parent) = atlas_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let planes: [(&Path, [u8; 4], bool); 3] =
        [(&result.diffuse, [0, 0, 0, 0], mip_flooding), (&result.normal, [128; 4], false), (&result.specular, [0, 0, 0, 255], false)];
    let mut written = 0;
    for (i, ((path, padding, flooding), format)) in planes.into_iter().zip(formats).enumerate() {
        let mut plane = padding.repeat(aw as usize * ah as usize);
        for block in &blocks {
            let tile = &loaded[block.index];
            let rgba: Cow<[u8]> = match i {
                0 => Cow::Borrowed(&tile.diffuse),
                1 => Cow::Owned(normal_plane(tile, dirs)),
                _ => Cow::Owned(specular_plane(tile, dirs)),
            };
            blit_rgba(&rgba, tile.w, tile.h, &mut plane, aw, block.x, block.y);
        }
        report(progress, &format!("object atlas: writing {}", path.display()), 0.92 + i as f32 * 0.02);
        match write_atlas_dds(path, aw, ah, &plane, format, flooding) {
            Ok(()) => written += 1,
            Err(e) => eprintln!("[lodgen atlas] DDS write skipped ({}): {e}", path.display()),
        }
    }
    write_atlas_map(map_path, &rows)?;
    result.atlas_size = (aw, ah);
    result.dds_written = written;
    report(progress, &format!("object atlas: done {} tiles {aw}x{ah} dds={written}/3", result.list.len()), 1.0);
    Ok(result)
}

pub fn pack_and_compose_atlas(tiles: &[(u32, u32, Vec<u8>)], atlas_size: u32) -> (u32, u32, Vec<u8>) {
    if tiles.is_empty() {
        return (1, 1, vec![0; 4]);
    }
    let mut blocks: Vec<BinBlock> =
        tiles.iter().enumerate().map(|(index, &(w, h, _))| BinBlock { index, w, h, x: 0, y: 0, fit: false }).collect();
    BinPacker::new(atlas_size, atlas_size).fit(&mut blocks);
    blocks.retain(|b| b.fit);
    let (ew, eh) = blocks.iter().fold((0, 0), |(w, h), b| (w.max(b.x + b.w), h.max(b.y + b.h)));
    let (aw, ah) = (next_pow2(ew.max(1)), next_pow2(eh.max(1)));
    let mut rgba = vec![0; aw as usize * ah as usize * 4];
    for block in &blocks {
        let (w, h, texels) = &tiles[block.index];
        blit_rgba(texels, *w, *h, &mut rgba, aw, block.x, block.y);
    }
    (aw, ah, rgba)
}

pub fn atlas_build_key(list: &AtlasList, textures: &[String], alpha_threshold: u8) -> String {
    match textures {
        [] => String::new(),
        [diffuse] => atlas_get_key(list, diffuse, "", "", alpha_threshold),
        [diffuse, normal] => atlas_get_key(list, diffuse, normal, "", alpha_threshold),
        [diffuse, normal, glow, ..] => atlas_get_key(list, diffuse, normal, glow, alpha_threshold),
    }
}

pub fn atlas_get_key(list: &AtlasList, diffuse: &str, normal: &str, glow: &str, alpha_threshold: u8) -> String {
    let mut d = strip_normalize_texture_path(diffuse);
    let n = if normal.is_empty() { String::new() } else { strip_normalize_texture_path(normal) };
    let lower = d.to_ascii_lowercase();
    if lower.contains("textures\\pbr\\")
        && let Some(at) = lower.find("linear.dds")
    {
        d.replace_range(at..at + "linear.dds".len(), ".dds");
    }
    let a = alpha_threshold / 16;
    let dn = get_normal_texture_name(&d);
    let mut probes = Vec::new();
    if !glow.is_empty() {
        probes.extend([format!("{d},{n},{glow}={a}"), format!("{d},{n},{glow}")]);
    }
    if !n.is_empty() {
        probes.extend([format!("{d},{n}={a}"), format!("{d},{n}")]);
    }
    probes.extend([format!("{d}={a}"), format!("{d},{dn}={a}"), format!("{d},{dn}")]);
    probes.into_iter().find(|probe| list.contains(probe)).unwrap_or(d)
}

pub fn get_normal_texture_name(diffuse: &str) -> String {
    format!("{}_n.dds", before_last_dds(diffuse))
}

/// One atlas tile loaded as an instance-array slice (diffuse, normal, specular at `edge` x `edge`).
pub(crate) fn load_atlas_tile_slice(
    data_dirs: &[PathBuf],
    key: &str,
    atlas_size: u32,
    max_tile_size: u32,
    edge: u32,
) -> Option<crate::objects::instance_layers::Slice> {
    let diffuse = key.split(',').next().unwrap_or_default();
    let tile = load_tile(&resolve_texture(data_dirs, diffuse)?, (1.0, 1.0), Some(data_dirs), (atlas_size, max_tile_size))?;
    let slice = |rgba: &[u8]| resize_rgba(rgba, tile.w, tile.h, edge, edge);
    Some([slice(&tile.diffuse), slice(&normal_plane(&tile, Some(data_dirs))), slice(&specular_plane(&tile, Some(data_dirs)))])
}

#[cfg(test)]
mod tests {
    use super::*;

    const RGBA8: &str = "R8G8B8A8_UNORM";

    fn rect() -> AtlasRect {
        AtlasRect::from_map_row(4, 4, 0, 0, 8, 8, "w.dds", false)
    }

    fn list_of(keys: &[&str]) -> AtlasList {
        let mut list = AtlasList::new();
        for key in keys {
            list.insert(key.to_string(), rect());
        }
        list
    }

    fn solid(path: &Path, w: u32, h: u32, rgba: [u8; 4], format: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        directxtex_native::write_dds_rgba_image(path, w, h, &rgba.repeat((w * h) as usize), format, false).unwrap();
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn map_rows_are_tab_separated_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m/a.txt");
        let row = AtlasMapRow {
            source: r"textures\lod\airport01_lod_d.dds".into(),
            tile_w: 256,
            tile_h: 256,
            x: 256,
            y: 0,
            atlas: r"textures\terrain\commonwealth\objects\commonwealth.objects.dds".into(),
            atlas_w: 4096,
            atlas_h: 2048,
        };
        write_atlas_map(&path, std::slice::from_ref(&row)).unwrap();
        assert_eq!(
            source_vfs::read_to_string(&path).unwrap(),
            "textures\\lod\\airport01_lod_d.dds\t256\t256\t256\t0\ttextures\\terrain\\commonwealth\\objects\\commonwealth.objects.dds\t4096\t2048\n"
        );
    }

    #[test]
    fn map_parsing_keeps_only_well_formed_rows() {
        let text = "textures\\lod\\a_d.dds\t128\t128\t0\t0\ttextures\\terrain\\w\\wobjects.dds\t1024\t1024\n\
                    textures\\lod\\b_d.dds\t64\t64\t128\t0\ttextures\\terrain\\w\\wobjects.dds\t1024\t1024\r\n\
                    bad\t1\t2\t3\t4\t5\t6\n\
                    c\t+1\t002\t3\t4\tx\t5\t6\n\
                    d\t1\t2\t3\t4\tx\t5\t4294967296\n\
                    e\t1\t-2\t3\t4\tx\t5\t6\n\
                    f\t1\t2\t3\t4\tx\t5\t6";
        let rows = parse_atlas_map(text);
        let sources: Vec<&str> = rows.iter().map(|r| r.source.as_str()).collect();
        assert_eq!(sources, [r"textures\lod\a_d.dds", r"textures\lod\b_d.dds", "c", "f"]);
        assert_eq!((rows[1].x, rows[1].atlas_h, rows[2].tile_w, rows[2].tile_h), (128, 1024, 1, 2));
        assert_eq!(parse_atlas_map("f\t1\t2\t3\t4\tx\t5\t6\r").len(), 0, "a CR without LF stays in the last field");
    }

    #[test]
    fn rects_inset_half_a_texel() {
        let r = AtlasRect::from_map_row(256, 128, 1024, 512, 4096, 2048, "a.dds", false);
        assert_eq!((r.pos_u, r.pos_v, r.texture_scale_u, r.texture_scale_v), (0.25, 0.25, 0.0625, 0.0625));
        assert_eq!((r.min_u, r.min_v), (1.0 / 8192.0, 1.0 / 4096.0));
        assert_eq!((r.max_u, r.max_v), (0.0625 - 1.0 / 8192.0, 0.0625 - 1.0 / 4096.0));
        assert_eq!((r.atlas_normal.as_str(), r.atlas_specular.as_str()), ("a_n.dds", "a_s.dds"));
        assert_eq!(r.uv_atlas(0.5, 0.25), (0.28125, 0.265625));

        let r = AtlasRect::from_map_row(256, 256, 0, 0, 4096, 4096, r"Textures\Terrain\W\Objects\WObjects.dds", false);
        assert_eq!(r.uv_atlas(0.5, 0.5), (0.03125, 0.03125));
        assert_eq!(r.atlas_normal, r"Textures\Terrain\W\Objects\WObjects_n.dds");
        assert_eq!(r.uv_atlas(0.0, 0.0), (1.0 / 8192.0, 1.0 / 8192.0));
        assert_eq!(r.uv_atlas(1.0, 1.0), (0.0625 - 1.0 / 8192.0, 0.0625 - 1.0 / 8192.0));
    }

    #[test]
    fn two_tiles_pack_side_by_side() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("tile_a_d.dds"), dir.path().join("tile_b_d.dds"));
        solid(&a, 4, 4, [255, 0, 0, 255], "BC1_UNORM");
        solid(&b, 4, 4, [0, 0, 255, 255], "BC1_UNORM");
        let (atlas, map) = (dir.path().join("WObjects.dds"), dir.path().join("WObjects.txt"));
        let result = build_atlas_from_tiles(&[a, b], &atlas, &map, 4096, 512, "BC2_UNORM", "BC1_UNORM", "BC5_UNORM").unwrap();
        assert_eq!((result.atlas_size, result.list.len(), result.dds_written), ((8, 4), 2, 3));
        assert_eq!(
            source_vfs::read_to_string(&map).unwrap(),
            "tile_a_d.dds\t4\t4\t0\t0\tWObjects.dds\t8\t4\ntile_b_d.dds\t4\t4\t4\t0\tWObjects.dds\t8\t4\n"
        );
        assert_eq!(result.list.iter().map(|(k, _)| k).collect::<Vec<_>>(), ["tile_a_d.dds", "tile_b_d.dds"]);
        assert_eq!(directxtex_native::read_dds_probe(&atlas).unwrap().mip_levels, 4);
        assert_eq!(result.normal, dir.path().join("WObjects_n.dds"));
    }

    #[test]
    fn a_tile_with_a_normal_sibling_keys_both_and_is_found_again() {
        let dir = tempfile::tempdir().unwrap();
        let diffuse = dir.path().join("Textures/lod/brick01_lod_d.dds");
        solid(&diffuse, 4, 4, [90, 90, 90, 255], "BC1_UNORM");
        solid(&dir.path().join("Textures/lod/brick01_lod_n.dds"), 4, 4, [128, 128, 255, 255], "BC1_UNORM");
        let out = dir.path().join("out");
        let result =
            build_atlas_from_tiles(&[diffuse], &out.join("WObjects.dds"), &out.join("WObjects.txt"), 4096, 512, "BC2_UNORM", "BC1_UNORM", "BC5_UNORM")
                .unwrap();
        let keys: Vec<&str> = result.list.iter().map(|(k, _)| k).collect();
        assert_eq!(keys, [r"textures\lod\brick01_lod_d.dds,textures\lod\brick01_lod_n.dds"]);
        let key = atlas_build_key(&result.list, &strings(&[r"textures\lod\brick01_lod_d.dds", r"textures\lod\brick01_lod_n.dds", ""]), 128);
        assert!(result.list.contains(&key) && key.contains(','), "{key}");
    }

    #[test]
    fn texture_paths_normalise_under_textures() {
        for (from, to) in [
            (r"Data\Textures\LOD\foo_d.dds", r"Textures\LOD\foo_d.dds"),
            ("Data/Textures/LOD/foo_d.dds", r"Textures\LOD\foo_d.dds"),
            (r"Data\LOD\foo_d.dds", r"Textures\LOD\foo_d.dds"),
            (r"LOD\foo_d.dds", r"Textures\LOD\foo_d.dds"),
            (r"Textures\LOD\foo_d.dds", r"Textures\LOD\foo_d.dds"),
            (r"data\textures\lod\foo_d.dds", r"textures\lod\foo_d.dds"),
            ("a_d.dds", "a_d.dds"),
        ] {
            assert_eq!(strip_normalize_texture_path(from), to, "{from}");
        }
    }

    #[test]
    fn planes_come_from_siblings_or_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        solid(&path("tile_d.dds"), 4, 4, [31, 61, 91, 255], RGBA8);
        solid(&path("tile_n.dds"), 4, 4, [110, 130, 250, 255], RGBA8);
        solid(&path("tile_s.dds"), 4, 4, [17, 29, 41, 255], RGBA8);
        std::fs::write(path("bad_d.dds"), b"invalid DDS").unwrap();
        let tiles = [path("bad_d.dds"), path("missing_d.dds"), path("tile_d.dds")];
        let check = |normal: Vec<u8>, specular: Vec<u8>| {
            let result = build_atlas_from_tiles(&tiles, &path("out.dds"), &path("out.txt"), 4, 4, RGBA8, RGBA8, RGBA8).unwrap();
            assert_eq!((result.atlas_size, result.list.len(), result.dds_written), ((4, 4), 1, 3));
            for (written, plane) in [(&result.diffuse, [31, 61, 91, 255].repeat(16)), (&result.normal, normal), (&result.specular, specular)] {
                write_atlas_dds(&path("reference.dds"), 4, 4, &plane, RGBA8, false).unwrap();
                assert_eq!(source_vfs::read(written).unwrap(), source_vfs::read(path("reference.dds")).unwrap(), "{}", written.display());
            }
            let row = &parse_atlas_map(&source_vfs::read_to_string(path("out.txt")).unwrap())[0];
            assert_eq!((row.x, row.y, row.tile_w, row.tile_h), (0, 0, 4, 4));
            assert!(row.source.contains(','), "{}", row.source);
        };
        check([110, 130, 250, 255].repeat(16), [17, 29, 41, 255].repeat(16));
        std::fs::write(path("tile_n.dds"), b"invalid DDS").unwrap();
        std::fs::remove_file(path("tile_s.dds")).unwrap();
        check(flat_normal_rgba(4, 4), neutral_specular_rgba(4, 4));
    }

    #[test]
    fn specular_scale_rounds_then_clamps() {
        let mut rgba = vec![40, 255, 7, 255, 200, 128, 7, 255];
        scale_specular(&mut rgba, (2.0, 0.5));
        assert_eq!(rgba, [80, 128, 7, 255, 255, 64, 7, 255]);
    }

    #[test]
    fn dilation_floods_hidden_rgb_from_the_nearest_visible_texel() {
        let mut rgba = vec![0u8; 100];
        rgba[48..52].copy_from_slice(&[40, 80, 120, 128]);
        assert!(dilate_transparent_rgb(5, 5, &mut rgba));
        assert!(rgba.chunks_exact(4).all(|t| t[..3] == [40, 80, 120]));
        assert_eq!((rgba[51], rgba[3], rgba[99]), (128, 0, 0));
        assert!(!dilate_transparent_rgb(5, 5, &mut [0u8; 100]), "nothing visible");
    }

    #[test]
    fn dilation_takes_the_first_parent_in_scan_order() {
        // 3x2, `H H 9 / 5 H H`: hidden texel 0 meets the 5 first, so level 0 is [5, 9] although the 9 comes first
        // in raster order, and the 5 claims every hidden texel it touches.
        let hidden = [0, 0, 0, 0];
        let mut rgba = [hidden, hidden, [9, 9, 9, 255], [5, 5, 5, 255], hidden, hidden].concat();
        assert!(dilate_transparent_rgb(3, 2, &mut rgba));
        let (five, nine) = ([5, 5, 5, 0], [9, 9, 9, 0]);
        assert_eq!(rgba, [five, five, [9, 9, 9, 255], [5, 5, 5, 255], five, nine].concat());
    }

    #[test]
    fn the_linear_diffuse_writer_floods_and_encodes_srgb() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.dds");
        let mut rgba = vec![0u8; 64];
        rgba[..4].copy_from_slice(&[55, 13, 4, 255]);
        write_linear_diffuse_atlas_dds(&path, 4, 4, &rgba, RGBA8, true).unwrap();
        let probe = directxtex_native::read_dds_probe(&path).unwrap();
        assert_eq!((probe.dxgi_format, probe.mip_levels), (28, 3));
        let image = directxtex_native::read_dds_rgba_image(&path).unwrap();
        let texel = &image.rgba[4..8];
        assert!(texel[..3].iter().zip([128i32, 64, 34]).all(|(&got, want)| (i32::from(got) - want).abs() <= 1), "{texel:?}");
        assert_eq!(texel[3], 0);
    }

    #[test]
    fn an_instancing_slice_loads_the_tile_at_the_slice_size() {
        let dir = tempfile::tempdir().unwrap();
        solid(&dir.path().join("textures/x/a_d.dds"), 64, 64, [200, 100, 50, 255], RGBA8);
        solid(&dir.path().join("textures/x/a_n.dds"), 64, 64, [128, 128, 255, 255], RGBA8);
        let dirs = [dir.path().to_path_buf()];
        let [diffuse, normal, specular] =
            load_atlas_tile_slice(&dirs, r"textures\x\a_d.dds,textures\x\a_n.dds", 4096, 512, 256).unwrap();
        assert_eq!(&diffuse[..4], [200, 100, 50, 255]);
        assert_eq!((diffuse.len(), normal.len(), specular.len()), (262_144, 262_144, 262_144));
        assert!(load_atlas_tile_slice(&dirs, r"textures\x\none_d.dds", 4096, 512, 256).is_none());
    }

    #[test]
    fn dropping_keeps_the_sorted_prefix_before_the_first_misfit() {
        let tile = |w: u32| LoadedTile {
            w,
            h: w,
            diffuse: Vec::new(),
            diffuse_rel: w.to_string(),
            normal: None,
            specular: None,
            specular_scale: (1.0, 1.0),
        };
        let mut loaded = vec![tile(100), tile(3000), tile(3000)];
        let blocks = pack(&mut loaded, 4096);
        assert_eq!(loaded.iter().map(|t| t.w).collect::<Vec<_>>(), [3000]);
        assert_eq!(blocks, [BinBlock { index: 0, w: 3000, h: 3000, x: 0, y: 0, fit: true }]);

        let mut loaded = vec![tile(8), tile(4), tile(4)];
        assert_eq!(pack(&mut loaded, 8).iter().map(|b| (b.index, b.x, b.y)).collect::<Vec<_>>(), [(0, 0, 0)]);
    }

    #[test]
    fn small_helpers() {
        assert_eq!([0, 1, 3, 4, 5, 4097].map(next_pow2), [1, 1, 4, 4, 8, 8192]);
        assert_eq!(sibling_dds(Path::new("x/W.Objects.dds"), "_n"), Path::new("x/W.Objects_n.dds"));
        assert_eq!(sibling_dds(Path::new("a.dds"), "_n"), Path::new("a_n.dds"));
        assert_eq!(sibling_dds(Path::new(""), "_n"), Path::new(".").join("atlas_n.dds"));
        assert_eq!(data_relative_path(Path::new("D:/out/MyTextures/Terrain/a.dds")), r"Textures\Terrain\a.dds");
        assert_eq!(data_relative_path(Path::new("D:/out/a.dds")), "a.dds");
        assert_eq!(sibling_name("Rock01_D.dds", "_n.dds").as_deref(), Some("rock01_n.dds"));
        assert_eq!(sibling_name("rock.DDS", "_s.dds").as_deref(), Some("rock_s.dds"));
        assert_eq!(sibling_name("rock.png", "_s.dds"), None);
        assert_eq!(lod_material_path("Data\\Materials\\LOD\\Rock.BGSM \0").as_deref(), Some(r"lod\rock.bgsm"));
        assert_eq!(lod_material_path("materials/lod/a.bgsm").as_deref(), Some(r"lod\a.bgsm"));
        assert_eq!(lod_material_path(r"architecture\a.bgsm"), None);
        assert_eq!(pack_and_compose_atlas(&[], 4096), (1, 1, vec![0; 4]));
        let mut dst = vec![0u8; 16];
        blit_rgba(&[1, 2, 3, 4, 5, 6, 7, 8], 1, 2, &mut dst, 2, 1, 1);
        assert_eq!(dst, [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4]);
    }

    #[test]
    fn keys_probe_the_suffixed_forms_first() {
        let list = list_of(&["a_d.dds,a_n.dds=8", "a_d.dds,a_n.dds"]);
        assert_eq!(atlas_get_key(&list, "a_d.dds", "a_n.dds", "", 128), "a_d.dds,a_n.dds=8");
        assert_eq!(atlas_get_key(&list_of(&["a_d.dds,a_n.dds"]), "a_d.dds", "a_n.dds", "", 128), "a_d.dds,a_n.dds");
        assert_eq!(atlas_get_key(&AtlasList::new(), r"textures\pbr\x_linear.dds", "", "", 0), r"textures\pbr\x_.dds");
        assert_eq!(get_normal_texture_name("a_d.dds"), "a_d_n.dds");
        assert_eq!(get_normal_texture_name(r"textures\lod\airport01_lod_d.dds"), r"textures\lod\airport01_lod_d_n.dds");
        let list = list_of(&[r"textures\rock\rock01_d.dds,textures\rock\rock01_n.dds"]);
        let textures = strings(&[r"Data\Textures\Rock\Rock01_d.dds", r"textures\rock\rock01_n.dds", ""]);
        assert_eq!(atlas_build_key(&list, &textures, 0), r"Textures\Rock\Rock01_d.dds,textures\rock\rock01_n.dds");
        assert!(!list.contains(&atlas_build_key(&list, &strings(&[r"textures\other_d.dds"]), 0)));
        let list = list_of(&["diff_d.dds,diff_n.dds"]);
        assert_eq!(atlas_build_key(&list, &strings(&["diff_d.dds", "diff_n.dds", ""]), 0), "diff_d.dds,diff_n.dds");
        assert_eq!(atlas_build_key(&AtlasList::new(), &strings(&[r"lod\x_d.dds"]), 77), r"Textures\lod\x_d.dds");
        assert_eq!(atlas_build_key(&AtlasList::new(), &[], 0), "");
        let list = list_of(&[r"textures\rock\rock01.dds,textures\rock\rock01_n.dds"]);
        assert!(list.contains(&atlas_build_key(&list, &strings(&[r"textures\rock\rock01.dds", r"textures\rock\other_n.dds", ""]), 0)));
    }

    #[test]
    fn the_list_keeps_first_positions_and_lowercase_keys() {
        let mut list = AtlasList::new();
        list.insert("B".into(), rect());
        list.insert_key("a".into(), rect());
        list.insert("b".into(), AtlasRect::from_map_row(1, 1, 0, 0, 2, 2, "z.dds", true));
        assert_eq!(list.iter().map(|(k, _)| k).collect::<Vec<_>>(), ["b", "a"]);
        assert!(list.get("B").unwrap().hd_texture && list.contains("A") && list.len() == 2);
    }
}
