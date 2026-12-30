//! Starfield CE2 material (projected from `materialsbeta.cdb`) to an FO4 material plus every texture it names.
//!
//! Layers are flattened into one FO4 spec/gloss set (`_d`/`_n`/`_s`/`_g`), sampled in layer 0's UV space when there is
//! one layer and in mesh UV space otherwise. Lit models give a BGSM v22-shaped record the caller downgrades to v2; effect
//! models give a BGEM. A texture used unchanged is copied (sRGB headers relabelled UNORM); everything else is baked to
//! `textures/<ns>/materials/<material path>_<role>.dds`. Native-assets runs ship the `.mat` files as authored instead.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::bgem::{BGEM_SIGNATURE, BgemData};
use crate::bgsm::BgsmData;
use crate::cdb_to_bgsm::{default_bgsm, default_header};
use crate::ce2::{Ce2BlenderPayload, Ce2LayerPayload, Ce2MaterialPayload, Ce2TextureSetPayload, Ce2UvStreamPayload};
use crate::pbr::{PbrToSpecGlossParams, convert_pixel};

#[derive(Debug, Clone)]
pub enum SfMaterial {
    Bgsm(BgsmData),
    Bgem(BgemData),
}

pub struct SfTexture {
    /// Data-relative: `textures/...`.
    pub path: String,
    pub bytes: Vec<u8>,
}

/// A mod's textures laid over the game's, by the name materials give them (`a/b_color.dds`, see [`texture_rel`]).
pub type ModTextures = HashMap<String, PathBuf>;

pub struct SfConverted {
    pub material: SfMaterial,
    pub textures: Vec<SfTexture>,
    pub warnings: Vec<String>,
}

/// Starfield PBR -> FO4 spec/gloss defaults of the texture phase (`convert_textures_v2`).
const LEGACY_PARAMS: PbrToSpecGlossParams =
    PbrToSpecGlossParams { ao_multiplier: 0.5, specular_multiplier: 1.0, gloss_multiplier: 1.0 };
/// shortcut: bakes are capped at 2048 px (FO4's usual ceiling); raise it if 4k sources must keep their detail.
const MAX_BAKE: usize = 2048;
/// The LOD atlas shrinks its tiles to this anyway.
const MAX_FAR_BAKE: usize = 512;
const CONSTANT: usize = 4;
const BLEND_ADDITIVE: i32 = 1;
const BLEND_POSITION_CONTRAST: i32 = 2;
pub const GLASS_CUBEMAP: &str = "Shared/Cubemaps/mipblur_DefaultOutside1.dds";

pub fn output_material_path(mat_path: &str, effect: bool) -> String {
    let stem = if mat_path.to_ascii_lowercase().ends_with(".mat") { &mat_path[..mat_path.len() - 4] } else { mat_path };
    format!("{stem}.{}", if effect { "bgem" } else { "bgsm" })
}

pub fn convert(
    material: &Ce2MaterialPayload,
    source_root: &Path,
    mat_path: &str,
    texture_namespace: &str,
) -> Result<SfConverted, String> {
    bake(material, source_root, mat_path, texture_namespace, None, &ModTextures::new())
}

/// The textures [`convert`] wrote for the game's `material` that a mod's textures change, baked again with them.
/// The rest of the set, and the material itself, stay the ones the main conversion shipped.
pub fn convert_modded(
    material: &Ce2MaterialPayload,
    source_root: &Path,
    mat_path: &str,
    texture_namespace: &str,
    mod_textures: &ModTextures,
) -> Result<SfConverted, String> {
    bake(material, source_root, mat_path, texture_namespace, None, mod_textures)
}

/// Every texture `material` samples, as [`ModTextures`] names them.
pub fn material_textures(material: &Ce2MaterialPayload) -> impl Iterator<Item = String> + '_ {
    let layers = material.layers.iter().flat_map(|layer| {
        let set = &layer.texture_set;
        [&set.diffuse, &set.normal, &set.opacity, &set.rough, &set.metal, &set.ao, &set.emissive]
    });
    layers.chain(material.blenders.iter().map(|blender| &blender.mask_texture)).map(|path| texture_rel(path)).filter(|path| !path.is_empty())
}

/// The material a distant model draws with: small maps, each its own file, no glow. FO4 cannot blend layers by vertex
/// colour, so such a layer blends by `vertex_color`, the mean over the meshes that use the material.
pub fn convert_far(
    material: &Ce2MaterialPayload,
    source_root: &Path,
    mat_path: &str,
    texture_namespace: &str,
    vertex_color: [f32; 4],
) -> Result<SfConverted, String> {
    bake(material, source_root, mat_path, texture_namespace, Some(vertex_color), &ModTextures::new())
}

fn bake(
    material: &Ce2MaterialPayload,
    source_root: &Path,
    mat_path: &str,
    texture_namespace: &str,
    far: Option<[f32; 4]>,
    mod_textures: &ModTextures,
) -> Result<SfConverted, String> {
    if material.layers.is_empty() {
        return Err(format!("CE2Material {mat_path:?} has no layers"));
    }
    let max_size = if far.is_some() { MAX_FAR_BAKE } else { MAX_BAKE };
    let mut sources = Sources { root: source_root, mod_textures, max_size: far.map(|_| max_size), images: HashMap::new(), warnings: Vec::new() };
    for path in material_textures(material) {
        sources.load(&path);
    }
    if let Some(unread) = material_textures(material).find(|path| mod_textures.contains_key(path) && sources.get(path).is_none()) {
        return Err(format!("the mod's textures/{unread} cannot be read"));
    }
    let bake = Bake::new(material, &sources, max_size, far.unwrap_or([1.0; 4]));
    let ns = texture_namespace.trim().trim_matches(|c| c == '/' || c == '\\');
    let baked_slot = |role: &str| with_ns(ns, &format!("materials/{}_{role}.dds", material_rel(mat_path)));
    let mut out = Outputs { textures: Vec::new() };
    let surface = &material.surface;
    let layer0 = &material.layers[0];
    let single = material.layers.len() == 1;
    let modded = |path: &str| mod_textures.contains_key(&texture_rel(path));
    let mask_modded = !single && material.blenders.iter().any(|blender| modded(&blender.mask_texture));
    // Without a mod every map ships; with one, only those its textures feed.
    let ships = |feeds: &dyn Fn(&LayerView<'_>) -> bool| mod_textures.is_empty() || mask_modded || bake.layers.iter().any(feeds);
    let ships_n = ships(&|l| modded(&l.set().normal));
    let ships_d = ships(&|l| [&l.set().diffuse, &l.set().metal, &l.set().ao, &l.set().opacity].into_iter().any(|path| modded(path)));
    let ships_s = ships(&|l| modded(&l.set().rough) || modded(&l.set().metal) || (l.metallic() && modded(&l.set().diffuse)));
    let ships_g = ships(&|l| modded(&l.set().emissive));
    let uses_alpha = surface.has_opacity || bake.layers.iter().any(|l| l.opacity.is_some()) || surface.effect;
    let any = |pick: fn(&LayerView<'_>) -> bool| bake.layers.iter().any(pick);
    let emissive = far.is_none() && surface.emissive && any(|l| l.emits());
    let metal_scalar = material.layers.iter().any(|l| l.material.metalness > 0.0 && l.texture_set.metal.is_empty());
    let aux_constant = single
        && !any(|l| l.rough.is_some() || l.metal.is_some() || l.ao.is_some())
        && !metal_scalar;

    let main = bake.size();
    let pixel = |t: &Texel| encode(t, uses_alpha);
    let [d, n, aux, glow] = bake.render(main, pixel);
    let (aux_size, spec) = if aux_constant {
        let [_, _, spec, _] = bake.render((CONSTANT, CONSTANT), pixel);
        ((CONSTANT, CONSTANT), spec)
    } else {
        (main, aux)
    };

    let normal_slot = match bake.passthrough_normal().filter(|_| far.is_none()) {
        Some(path) => out.copy(ships_n, &sources, path, ns)?,
        None if bake.layers.iter().any(|l| l.normal.is_some()) || !single => {
            out.bake(ships_n, baked_slot("n"), main, &n, "BC5_UNORM")?
        }
        None => String::new(),
    };
    let diffuse_slot = match bake.passthrough_color(uses_alpha).filter(|_| far.is_none()) {
        Some(path) => out.copy(ships_d, &sources, path, ns)?,
        None => out.bake(ships_d, baked_slot("d"), main, &d, if uses_alpha { "BC3_UNORM" } else { "BC1_UNORM" })?,
    };
    if surface.effect {
        let mut bgem = effect_bgem(material, &bake);
        bgem.BaseTexture = diffuse_slot;
        bgem.NormalTexture = normal_slot;
        return Ok(SfConverted { material: SfMaterial::Bgem(bgem), textures: out.textures, warnings: sources.warnings });
    }

    let mut bgsm = default_bgsm(default_header(22));
    set_header(&mut bgsm.header, &bake, uses_alpha, layer0.material.alpha, surface);
    bgsm.DiffuseTexture = diffuse_slot;
    bgsm.NormalTexture = normal_slot;
    bgsm.SmoothSpecTexture = out.bake(ships_s, baked_slot("s"), aux_size, &spec, "BC5_UNORM")?;
    bgsm.Smoothness = 1.0;
    if emissive {
        bgsm.GlowTexture = Some(match bake.passthrough_emissive() {
            Some(path) => out.copy(ships_g, &sources, path, ns)?,
            None => out.bake(ships_g, baked_slot("g"), main, &glow, "BC1_UNORM")?,
        });
        bgsm.Glowmap = true;
        bgsm.EmitEnabled = true;
        // Kept out of the glow map: the weapon displays recolour their digits through it at runtime.
        bgsm.EmittanceColor = Some(surface.emissive_tint);
        bgsm.EmittanceMult = 1.0;
    }
    Ok(SfConverted { material: SfMaterial::Bgsm(bgsm), textures: out.textures, warnings: sources.warnings })
}

impl SfMaterial {
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            SfMaterial::Bgsm(bgsm) => crate::bgsm::write(bgsm),
            SfMaterial::Bgem(bgem) => crate::bgem::write(bgem),
        }
    }
}

fn set_header(header: &mut crate::base::BaseHeader, bake: &Bake<'_>, uses_alpha: bool, alpha: f32, surface: &crate::ce2::Ce2SurfacePayload) {
    let uv = bake.header_uv();
    header.u_scale = uv.scale_u;
    header.v_scale = uv.scale_v;
    header.u_offset = uv.offset_u;
    header.v_offset = uv.offset_v;
    header.tile_u = uv.address_mode == 0;
    header.tile_v = uv.address_mode == 0;
    header.alpha = alpha;
    header.decal = surface.decal;
    if uses_alpha && !surface.effect {
        header.alpha_test = true;
        header.alpha_test_ref = if surface.alpha_test_threshold > 0.0 {
            (surface.alpha_test_threshold.clamp(0.0, 1.0) * 255.0).round() as u8
        } else {
            128
        };
    }
}

fn effect_bgem(material: &Ce2MaterialPayload, bake: &Bake<'_>) -> BgemData {
    let surface = &material.surface;
    let mut header = default_header(2);
    header.signature = BGEM_SIGNATURE;
    set_header(&mut header, bake, true, material.layers[0].material.alpha, surface);
    // FO4 effect materials blend (SrcAlpha, InvSrcAlpha) and leave the depth buffer alone.
    header.alpha_blend_mode0 = 1;
    header.zbuffer_write = false;
    header.env_mapping = Some(surface.glass);
    header.env_mapping_mask_scale = Some(1.0);
    header.mask_writes = None;
    let falloff = surface.falloff.unwrap_or([0.0, 90.0, 1.0, 1.0]);
    BgemData {
        header,
        EnvmapTexture: if surface.glass { GLASS_CUBEMAP.to_owned() } else { String::new() },
        EffectLightingEnabled: !surface.emissive_only,
        FalloffEnabled: surface.falloff.is_some(),
        SoftEnabled: surface.soft_depth.is_some(),
        BaseColor: if surface.emissive { surface.emissive_tint } else { [1.0; 3] },
        BaseColorScale: 1.0,
        FalloffStartAngle: falloff[0],
        FalloffStopAngle: falloff[1],
        FalloffStartOpacity: falloff[2],
        FalloffStopOpacity: falloff[3],
        LightingInfluence: 1.0,
        SoftDepth: surface.soft_depth.unwrap_or(100.0),
        ..BgemData::default()
    }
}

fn to_u8(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// `[_d, _n, _s, _g]`, RGBA8.
fn encode(t: &Texel, uses_alpha: bool) -> [[u8; 4]; 4] {
    let alpha = to_u8(if uses_alpha { t.opacity } else { 1.0 });
    let px = convert_pixel(t.color, t.metal, t.rough, Some(t.ao), LEGACY_PARAMS);
    [
        [to_u8(px.diffuse[0]), to_u8(px.diffuse[1]), to_u8(px.diffuse[2]), alpha],
        [to_u8(t.normal[0]), to_u8(t.normal[1]), 255, 255],
        [to_u8(px.specular[0]), to_u8(px.gloss), 0, 255],
        [to_u8(t.emissive[0]), to_u8(t.emissive[1]), to_u8(t.emissive[2]), 255],
    ]
}

struct Img {
    w: usize,
    h: usize,
    px: Vec<u8>,
}

impl Img {
    fn sample(&self, uv: [f32; 2], clamp: bool) -> [f32; 4] {
        let coord = |t: f32, size: usize| {
            let t = if clamp { t.clamp(0.0, 1.0) } else { t - t.floor() };
            let f = t * size as f32 - 0.5;
            let i0 = f.floor();
            let frac = f - i0;
            let wrap = |i: i64| if clamp { i.clamp(0, size as i64 - 1) as usize } else { i.rem_euclid(size as i64) as usize };
            (wrap(i0 as i64), wrap(i0 as i64 + 1), frac)
        };
        let (x0, x1, fx) = coord(uv[0], self.w);
        let (y0, y1, fy) = coord(uv[1], self.h);
        let at = |x: usize, y: usize, c: usize| self.px[(y * self.w + x) * 4 + c] as f32 / 255.0;
        std::array::from_fn(|c| {
            let top = at(x0, y0, c) * (1.0 - fx) + at(x1, y0, c) * fx;
            let bottom = at(x0, y1, c) * (1.0 - fx) + at(x1, y1, c) * fx;
            top * (1.0 - fy) + bottom * fy
        })
    }
}

struct Sources<'a> {
    root: &'a Path,
    mod_textures: &'a ModTextures,
    /// Decodes the largest mip within this size instead of the full image.
    max_size: Option<usize>,
    images: HashMap<String, Option<Img>>,
    warnings: Vec<String>,
}

impl Sources<'_> {
    fn file(&self, path: &str) -> PathBuf {
        let rel = texture_rel(path);
        self.mod_textures.get(&rel).cloned().unwrap_or_else(|| self.root.join("textures").join(rel))
    }

    /// An absent or unreadable map drops its slot (with a warning) instead of failing the material.
    fn load(&mut self, path: &str) {
        let key = texture_rel(path);
        if key.is_empty() || self.images.contains_key(&key) {
            return;
        }
        let image = read_source(&self.file(path), self.max_size).map_err(|error| self.warnings.push(format!("texture {path}: {error}"))).ok();
        self.images.insert(key, image);
    }

    fn get(&self, path: &str) -> Option<&Img> {
        self.images.get(&texture_rel(path)).and_then(Option::as_ref)
    }
}

/// Source bytes as FO4 can sample them: Starfield's BC5_SNORM normals shift to BC5_UNORM, sRGB headers become UNORM.
/// The decoder linearises an sRGB format, and a bake stores its texels in gamma space.
fn source_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let mut bytes = source_vfs::read(path).map_err(|error| error.to_string())?;
    crate::bc5_snorm::shift_bc5_snorm_dds(&mut bytes).map_err(|error| error.to_string())?;
    if bytes.get(84..88) == Some(b"DX10") {
        let dxgi = u32::from_le_bytes(bytes[128..132].try_into().unwrap());
        if let Some(unorm) = unorm_of_srgb(dxgi) {
            bytes[128..132].copy_from_slice(&unorm.to_le_bytes());
        }
    }
    Ok(bytes)
}

fn read_source(path: &Path, max_size: Option<usize>) -> Result<Img, String> {
    let bytes = source_bytes(path)?;
    let bytes = max_size.and_then(|max| without_large_mips(&bytes, max)).unwrap_or(bytes);
    let image = directxtex_native::read_dds_rgba_image_bytes(&bytes)?;
    Ok(Img { w: image.width as usize, h: image.height as usize, px: image.rgba })
}

/// The block-compressed DX10/BC4U/BC5U file starting at its first mip within `max` pixels; None when it already does or
/// has no such mip.
fn without_large_mips(dds: &[u8], max: usize) -> Option<Vec<u8>> {
    let word = |at: usize| Some(u32::from_le_bytes(dds.get(at..at + 4)?.try_into().unwrap()) as usize);
    let (block, data) = match dds.get(84..88)? {
        b"DX10" => match word(128)? {
            70..=72 | 79..=81 => (8, 148),
            73..=78 | 82..=84 | 94..=99 => (16, 148),
            _ => return None,
        },
        b"DXT1" | b"BC4U" => (8, 128),
        b"DXT3" | b"DXT5" | b"BC5U" | b"ATI2" => (16, 128),
        _ => return None,
    };
    let (mut h, mut w, mips) = (word(12)?, word(16)?, word(28)?);
    let (mut skipped, mut at) = (0, data);
    while w.max(h) > max && skipped + 1 < mips {
        at += w.div_ceil(4) * h.div_ceil(4) * block;
        (w, h, skipped) = ((w / 2).max(1), (h / 2).max(1), skipped + 1);
    }
    let rest = dds.get(at..).filter(|_| skipped > 0)?;
    let mut out = dds[..data].to_vec();
    for (field, value) in [(12, h), (16, w), (20, w.div_ceil(4) * h.div_ceil(4) * block), (28, mips - skipped)] {
        out[field..field + 4].copy_from_slice(&(value as u32).to_le_bytes());
    }
    out.extend_from_slice(rest);
    Some(out)
}

#[derive(Clone, Copy)]
struct Texel {
    color: [f32; 3],
    normal: [f32; 2],
    opacity: f32,
    rough: f32,
    metal: f32,
    ao: f32,
    emissive: [f32; 3],
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// `position` moves the mask's threshold, `contrast` sets the width of the ramp around it.
fn position_contrast(mask: f32, position: f32, contrast: f32) -> f32 {
    let offset = (position - 0.5) * 3.17;
    let threshold = 0.5 + offset + offset.powi(3);
    let half_width = (contrast * position.min(1.0 - position)).max(0.001);
    ((mask - threshold) / (2.0 * half_width) + 0.5).clamp(0.0, 1.0)
}

fn add_normals(base: [f32; 2], detail: [f32; 2]) -> [f32; 2] {
    let unpack = |n: [f32; 2]| {
        let [x, y] = n.map(|c| c * 2.0 - 1.0);
        [x, y, (1.0 - x * x - y * y).max(0.0).sqrt()]
    };
    let (a, b) = (unpack(base), unpack(detail));
    let sum = [a[0] + b[0], a[1] + b[1], a[2] * b[2]];
    let length = sum.iter().map(|c| c * c).sum::<f32>().sqrt().max(1e-6);
    [0.5 + 0.5 * sum[0] / length, 0.5 + 0.5 * sum[1] / length]
}

impl Texel {
    /// Only the channels the blender names change: a fabric weave over a coat leaves the coat its colour.
    fn blend(&mut self, top: &Texel, t: f32, blender: &Ce2BlenderPayload) {
        let [color, metal, rough, normal, additive_normal, _, ao, _] = blender.bool_params;
        let mix = |base: f32, top: f32| lerp(base, if blender.mode == BLEND_ADDITIVE { base + top } else { top }, t).clamp(0.0, 1.0);
        if color {
            self.color = std::array::from_fn(|c| mix(self.color[c], top.color[c]));
            self.emissive = std::array::from_fn(|c| mix(self.emissive[c], top.emissive[c]));
        }
        if normal {
            let target = if additive_normal { add_normals(self.normal, top.normal) } else { top.normal };
            self.normal = std::array::from_fn(|c| lerp(self.normal[c], target[c], t));
        }
        if rough {
            self.rough = mix(self.rough, top.rough);
        }
        if metal {
            self.metal = mix(self.metal, top.metal);
        }
        if ao {
            self.ao = mix(self.ao, top.ao);
        }
    }
}

struct LayerView<'a> {
    layer: &'a Ce2LayerPayload,
    color: Option<&'a Img>,
    normal: Option<&'a Img>,
    opacity: Option<&'a Img>,
    rough: Option<&'a Img>,
    metal: Option<&'a Img>,
    ao: Option<&'a Img>,
    emissive: Option<&'a Img>,
}

impl LayerView<'_> {
    fn set(&self) -> &Ce2TextureSetPayload {
        &self.layer.texture_set
    }

    fn metallic(&self) -> bool {
        self.metal.is_some() || self.set().replacements.contains_key(&4) || self.layer.material.metalness > 0.0
    }

    fn emits(&self) -> bool {
        self.emissive.is_some() || self.layer.texture_set.replacements.get(&7).is_some_and(|color| color[..3] != [0.0; 3])
    }

    fn at(&self, uv: [f32; 2]) -> Texel {
        let clamp = self.layer.uv_stream.address_mode == 1;
        let replacements = &self.layer.texture_set.replacements;
        let slot = |image: Option<&Img>, index: u32, default: [f32; 4]| {
            image.map(|image| image.sample(uv, clamp)).or_else(|| replacements.get(&index).copied()).unwrap_or(default)
        };
        let props = &self.layer.material;
        let color = slot(self.color, 0, [1.0; 4]);
        let tint = props.color;
        let color: [f32; 3] = std::array::from_fn(|c| match props.color_mode {
            0 => color[c] * tint[c],
            _ => lerp(color[c], tint[c], tint[3]),
        });
        let normal = slot(self.normal, 1, [0.5, 0.5, 1.0, 1.0]);
        let intensity = self.layer.texture_set.normal_intensity;
        let emissive = slot(self.emissive, 7, [0.0, 0.0, 0.0, 1.0]);
        Texel {
            color,
            normal: [0.5 + (normal[0] - 0.5) * intensity, 0.5 + (normal[1] - 0.5) * intensity],
            opacity: slot(self.opacity, 2, [1.0; 4])[0],
            rough: slot(self.rough, 3, [1.0 - props.smoothness; 4])[0],
            metal: slot(self.metal, 4, [props.metalness; 4])[0],
            ao: slot(self.ao, 5, [1.0; 4])[0],
            emissive: [emissive[0], emissive[1], emissive[2]],
        }
    }
}

struct Bake<'a> {
    material: &'a Ce2MaterialPayload,
    layers: Vec<LayerView<'a>>,
    masks: Vec<(&'a Ce2BlenderPayload, Option<&'a Img>)>,
    max_size: usize,
    vertex_color: [f32; 4],
}

const IDENTITY_UV: Ce2UvStreamPayload =
    Ce2UvStreamPayload { scale_u: 1.0, scale_v: 1.0, offset_u: 0.0, offset_v: 0.0, channel: 0, address_mode: 0 };

fn uv_of(stream: &Ce2UvStreamPayload, m: [f32; 2]) -> [f32; 2] {
    [m[0] * stream.scale_u + stream.offset_u, m[1] * stream.scale_v + stream.offset_v]
}

impl<'a> Bake<'a> {
    fn new(material: &'a Ce2MaterialPayload, sources: &'a Sources<'a>, max_size: usize, vertex_color: [f32; 4]) -> Self {
        let layers = material
            .layers
            .iter()
            .map(|layer| {
                let set = &layer.texture_set;
                LayerView {
                    layer,
                    color: sources.get(&set.diffuse),
                    normal: sources.get(&set.normal),
                    opacity: sources.get(&set.opacity),
                    rough: sources.get(&set.rough),
                    metal: sources.get(&set.metal),
                    ao: sources.get(&set.ao),
                    emissive: sources.get(&set.emissive),
                }
            })
            .collect();
        let masks = material.blenders.iter().map(|blender| (blender, sources.get(&blender.mask_texture))).collect();
        Bake { material, layers, masks, max_size, vertex_color }
    }

    fn single(&self) -> bool {
        self.layers.len() == 1
    }

    /// One layer keeps its own UV transform in the header; flattened layers bake in mesh UV space.
    fn header_uv(&self) -> &Ce2UvStreamPayload {
        if self.single() { &self.material.layers[0].uv_stream } else { &IDENTITY_UV }
    }

    fn size(&self) -> (usize, usize) {
        let l0 = &self.layers[0];
        let first = [l0.color, l0.normal, l0.opacity, l0.emissive, l0.rough, l0.metal, l0.ao];
        let images: Vec<&Img> = if self.single() {
            first.into_iter().flatten().take(1).collect()
        } else {
            first.into_iter().flatten().chain(self.masks.iter().filter_map(|(_, mask)| *mask)).collect()
        };
        let (mut w, mut h) = images.iter().fold((0, 0), |(w, h), image| (w.max(image.w), h.max(image.h)));
        if w == 0 || h == 0 {
            return (CONSTANT, CONSTANT);
        }
        while w > self.max_size || h > self.max_size {
            w = (w / 2).max(1);
            h = (h / 2).max(1);
        }
        (w, h)
    }

    fn texel(&self, t: [f32; 2]) -> Texel {
        if self.single() {
            return self.layers[0].at(t);
        }
        let mut texel = self.layers[0].at(uv_of(&self.layers[0].layer.uv_stream, t));
        // shortcut: CharacterCombine and Skin blend like Linear; model them if a character material reads wrong in game.
        for (layer, (blender, mask)) in self.layers[1..].iter().zip(&self.masks) {
            let mut weight = match (mask, blender.mask_replacement) {
                (Some(mask), _) => mask.sample(uv_of(&blender.uv_stream, t), blender.uv_stream.address_mode == 1)[0],
                (None, Some(color)) => color[0],
                // Unused layers of a shader model have neither.
                (None, None) => continue,
            };
            // The channel names the vertex colour, not the mask: masks hold red only.
            if blender.bool_params[5] {
                weight *= self.vertex_color[blender.color_channel.clamp(0, 3) as usize];
            }
            let [_, _, position, contrast, intensity] = blender.float_params;
            weight = (weight * intensity).clamp(0.0, 1.0);
            if blender.mode == BLEND_POSITION_CONTRAST {
                weight = position_contrast(weight, position, contrast);
            }
            if weight > 0.0 {
                texel.blend(&layer.at(uv_of(&layer.layer.uv_stream, t)), weight, blender);
            }
        }
        texel
    }

    fn render(&self, (w, h): (usize, usize), pixel: impl Fn(&Texel) -> [[u8; 4]; 4] + Sync) -> [Vec<u8>; 4] {
        let rows: Vec<[Vec<u8>; 4]> = (0..h)
            .into_par_iter()
            .map(|y| {
                let mut row: [Vec<u8>; 4] = std::array::from_fn(|_| Vec::with_capacity(w * 4));
                for x in 0..w {
                    let t = [(x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32];
                    for (out, px) in row.iter_mut().zip(pixel(&self.texel(t))) {
                        out.extend_from_slice(&px);
                    }
                }
                row
            })
            .collect();
        std::array::from_fn(|i| rows.iter().flat_map(|row| row[i].iter().copied()).collect())
    }

    fn unmodified(&self, image: Option<&Img>, path: &'a str, replacement: u32) -> Option<&'a str> {
        let l0 = &self.layers[0];
        (self.single() && image.is_some() && !l0.layer.texture_set.replacements.contains_key(&replacement)).then_some(path)
    }

    fn passthrough_normal(&self) -> Option<&'a str> {
        let l0 = &self.layers[0];
        if l0.layer.texture_set.normal_intensity != 1.0 {
            return None;
        }
        self.unmodified(l0.normal, &self.material.layers[0].texture_set.normal, 1)
    }

    fn passthrough_emissive(&self) -> Option<&'a str> {
        self.unmodified(self.layers[0].emissive, &self.material.layers[0].texture_set.emissive, 7)
    }

    /// The colour map is copied when nothing else feeds `_d`: no tint, metal, AO or opacity.
    fn passthrough_color(&self, uses_alpha: bool) -> Option<&'a str> {
        let l0 = &self.layers[0];
        let props = &l0.layer.material;
        let tinted = match props.color_mode {
            0 => props.color[..3] != [1.0; 3],
            _ => props.color[3] != 0.0,
        };
        let replaced = |slot| l0.layer.texture_set.replacements.contains_key(&slot);
        let ao = l0.ao.is_some() || replaced(5);
        if tinted || l0.metallic() || ao || uses_alpha {
            return None;
        }
        self.unmodified(l0.color, &self.material.layers[0].texture_set.diffuse, 0)
    }
}

/// `a/b_color.dds`: the lower-case path below `textures/`.
pub fn texture_rel(path: &str) -> String {
    let path = path.trim_end_matches('\0').trim().replace('\\', "/").to_ascii_lowercase();
    let path = path.trim_start_matches('/');
    let path = path.strip_prefix("data/").unwrap_or(path);
    path.strip_prefix("textures/").unwrap_or(path).to_owned()
}

fn material_rel(mat_path: &str) -> String {
    let path = mat_path.trim_end_matches('\0').trim().replace('\\', "/").to_ascii_lowercase();
    let path = path.trim_start_matches('/');
    let path = path.strip_prefix("data/").unwrap_or(path);
    let path = path.strip_prefix("materials/").unwrap_or(path);
    path.strip_suffix(".mat").unwrap_or(path).to_owned()
}

fn with_ns(ns: &str, rel: &str) -> String {
    if ns.is_empty() { rel.to_owned() } else { format!("{ns}/{rel}") }
}

fn unorm_of_srgb(dxgi: u32) -> Option<u32> {
    match dxgi {
        29 => Some(28),
        72 => Some(71),
        75 => Some(74),
        78 => Some(77),
        91 => Some(87),
        93 => Some(88),
        99 => Some(98),
        _ => None,
    }
}

struct Outputs {
    textures: Vec<SfTexture>,
}

impl Outputs {
    fn copy(&mut self, ships: bool, sources: &Sources<'_>, path: &str, ns: &str) -> Result<String, String> {
        let slot = with_ns(ns, &texture_rel(path));
        if !ships {
            return Ok(slot);
        }
        self.push(slot, source_bytes(&sources.file(path))?)
    }

    /// Stores `rgba` as given: baked `_d`/`_g` already hold the gamma-space bytes FO4 samples raw.
    fn bake(&mut self, ships: bool, slot: String, (w, h): (usize, usize), rgba: &[u8], format: &str) -> Result<String, String> {
        if !ships {
            return Ok(slot);
        }
        let bytes = directxtex_native::encode_dds_rgba8_array(w as u32, h as u32, &[rgba], format, false, false)?;
        self.push(slot, bytes)
    }

    fn push(&mut self, slot: String, bytes: Vec<u8>) -> Result<String, String> {
        let path = format!("textures/{slot}");
        if !self.textures.iter().any(|texture| texture.path == path) {
            self.textures.push(SfTexture { path, bytes });
        }
        Ok(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ce2::{Ce2MaterialPropsPayload, Ce2SurfacePayload};

    fn layer(set: [&str; 7]) -> Ce2LayerPayload {
        let [diffuse, normal, opacity, rough, metal, ao, emissive] = set.map(str::to_owned);
        Ce2LayerPayload {
            material: Ce2MaterialPropsPayload {
                smoothness: 0.5,
                metalness: 0.0,
                emissive_color: [0.0; 3],
                emissive_multiplier: 0.0,
                alpha: 1.0,
                color: [1.0, 1.0, 1.0, 0.0],
                color_mode: 1,
                use_vertex_color: false,
            },
            texture_set: Ce2TextureSetPayload {
                diffuse,
                normal,
                opacity,
                rough,
                metal,
                ao,
                emissive,
                replacements: Default::default(),
                normal_intensity: 1.0,
            },
            uv_stream: IDENTITY_UV,
            flipbook: None,
            name: String::new(),
        }
    }

    fn material(layers: Vec<Ce2LayerPayload>) -> Ce2MaterialPayload {
        Ce2MaterialPayload {
            name: "t".into(),
            object_path: String::new(),
            layers,
            blenders: Vec::new(),
            lod_materials: Vec::new(),
            conversion_blockers: Vec::new(),
            surface: Ce2SurfacePayload::default(),
        }
    }

    fn dds(root: &Path, rel: &str, w: u32, rgba: [u8; 4], format: &str) {
        let path = root.join("textures").join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let stored = format.trim_end_matches("_SRGB");
        let mut bytes = directxtex_native::encode_dds_rgba8_array(w, w, &[&rgba.repeat((w * w) as usize)], stored, false, false).unwrap();
        if stored != format {
            assert_eq!((&bytes[84..88], bytes[128]), (&b"DX10"[..], 71));
            bytes[128] = 72;
        }
        std::fs::write(&path, bytes).unwrap();
    }

    fn decode(converted: &SfConverted, slot: &str) -> Vec<u8> {
        let texture = converted.textures.iter().find(|t| t.path == format!("textures/{slot}")).unwrap_or_else(|| panic!("{slot} not written"));
        directxtex_native::read_dds_rgba_image_bytes(&texture.bytes).unwrap().rgba
    }

    fn bgsm(converted: &SfConverted) -> &BgsmData {
        match &converted.material {
            SfMaterial::Bgsm(bgsm) => bgsm,
            SfMaterial::Bgem(_) => panic!("expected BGSM"),
        }
    }

    const SET: [&str; 7] = ["Wall/W_color.dds", "Wall/W_normal.dds", "", "Wall/W_rough.dds", "Wall/W_metal.dds", "", ""];

    fn fixture() -> (tempfile::TempDir, Ce2MaterialPayload) {
        let dir = tempfile::tempdir().unwrap();
        dds(dir.path(), "wall/w_color.dds", 8, [200, 100, 50, 255], "BC1_UNORM_SRGB");
        dds(dir.path(), "wall/w_normal.dds", 8, [128, 128, 255, 255], "BC5_UNORM");
        dds(dir.path(), "wall/w_rough.dds", 8, [64, 64, 64, 255], "BC4_UNORM");
        dds(dir.path(), "wall/w_metal.dds", 8, [255, 255, 255, 255], "BC4_UNORM");
        (dir, material(vec![layer(SET)]))
    }

    #[test]
    fn legacy_bakes_metal_rough_into_spec_gloss_and_keeps_the_normal() {
        let (dir, mat) = fixture();
        let out = convert(&mat, dir.path(), "Materials/Wall/W.mat", "").unwrap();
        let bgsm = bgsm(&out);
        assert_eq!(bgsm.DiffuseTexture, "materials/wall/w_d.dds", "metal feeds _d, so it is baked");
        assert_eq!(bgsm.NormalTexture, "wall/w_normal.dds", "an unmodified normal is copied");
        assert_eq!(bgsm.SmoothSpecTexture, "materials/wall/w_s.dds");
        let s = decode(&out, "materials/wall/w_s.dds");
        assert!(s[1].abs_diff(191) <= 4, "gloss = 1 - rough, got {}", s[1]);
        // Fitted FO4 mask: 0.098 + 0.444 * smoothness + 0.434 * clamp(max F0 - 0.04, 0, 0.24).
        assert!(s[0].abs_diff(136) <= 4, "full metal spec mask, got {}", s[0]);
        let d = decode(&out, "materials/wall/w_d.dds");
        let want = [119u8, 58, 26];
        assert!(d[..3].iter().zip(want).all(|(&got, want)| got.abs_diff(want) <= 6), "full metal _d keeps the kernel's sRGB bytes, got {:?}", &d[..3]);
    }

    #[test]
    fn a_mods_texture_bakes_again_only_the_maps_it_feeds() {
        let (dir, mut mat) = fixture();
        let modded = tempfile::tempdir().unwrap();
        dds(modded.path(), "wall/w_color.dds", 8, [40, 200, 40, 255], "BC1_UNORM_SRGB");
        dds(modded.path(), "wall/w_normal.dds", 8, [200, 128, 255, 255], "BC5_UNORM");
        let over = |names: &[&str]| -> ModTextures { names.iter().map(|name| (name.to_string(), modded.path().join("textures").join(name))).collect() };
        let bake = |mat: &Ce2MaterialPayload, over: &ModTextures| convert_modded(mat, dir.path(), "Materials/Wall/W.mat", "", over).unwrap();
        let paths = |out: &SfConverted| out.textures.iter().map(|t| t.path.clone()).collect::<Vec<_>>();

        let color = over(&["wall/w_color.dds"]);
        let out = bake(&mat, &color);
        assert_eq!(paths(&out), ["textures/materials/wall/w_d.dds", "textures/materials/wall/w_s.dds"], "a metal's colour feeds its reflection too");
        let d = decode(&out, "materials/wall/w_d.dds");
        assert!(d[1] > d[0] && d[1] > d[2], "the mod's green, got {:?}", &d[..3]);
        assert_eq!(bgsm(&out).NormalTexture, "wall/w_normal.dds", "the game's normal keeps its name but does not ship");
        assert_eq!(paths(&bake(&mat, &over(&["wall/w_normal.dds"]))), ["textures/wall/w_normal.dds"]);

        mat.layers[0].texture_set.metal.clear();
        let plain = bake(&mat, &color);
        assert_eq!(paths(&plain), ["textures/wall/w_color.dds"], "an unmodified colour map keeps its own name");
        assert_eq!(material_textures(&mat).collect::<Vec<_>>(), ["wall/w_color.dds", "wall/w_normal.dds", "wall/w_rough.dds"]);
    }

    #[test]
    fn a_constant_emissive_slot_glows_in_the_materials_tint() {
        let (dir, mut mat) = fixture();
        mat.surface.emissive = true;
        mat.surface.emissive_tint = [1.0, 0.25, 0.0];
        assert!(!bgsm(&convert(&mat, dir.path(), "Materials/Wall/W.mat", "").unwrap()).EmitEnabled, "nothing to emit");
        mat.layers[0].texture_set.replacements.insert(7, [1.0; 4]);
        let out = convert(&mat, dir.path(), "Materials/Wall/W.mat", "").unwrap();
        assert!(bgsm(&out).EmitEnabled);
        assert_eq!(bgsm(&out).EmittanceColor, Some([1.0, 0.25, 0.0]));
        assert!(decode(&out, "materials/wall/w_g.dds")[..3].iter().all(|&c| c > 250));
    }

    #[test]
    fn metal_from_a_slot_replacement_is_baked_into_d() {
        let (dir, mut mat) = fixture();
        let set = &mut mat.layers[0].texture_set;
        set.metal.clear();
        set.replacements.insert(4, [1.0; 4]);
        let out = convert(&mat, dir.path(), "Materials/Wall/W.mat", "").unwrap();
        assert_eq!(bgsm(&out).DiffuseTexture, "materials/wall/w_d.dds", "replaced metal feeds _d, so it is baked");
        let d = decode(&out, "materials/wall/w_d.dds");
        let want = [119u8, 58, 26];
        assert!(d[..3].iter().zip(want).all(|(&got, want)| got.abs_diff(want) <= 6), "got {:?}", &d[..3]);
    }

    #[test]
    fn missing_maps_drop_their_slot_and_still_emit() {
        let dir = tempfile::tempdir().unwrap();
        let out = convert(&material(vec![layer(SET)]), dir.path(), "Materials/Wall/W.mat", "").unwrap();
        assert_eq!(out.warnings.len(), 4, "{:?}", out.warnings);
        let bgsm = bgsm(&out);
        assert_eq!(bgsm.DiffuseTexture, "materials/wall/w_d.dds");
        assert!(bgsm.NormalTexture.is_empty());
        assert_eq!(decode(&out, "materials/wall/w_d.dds").len(), CONSTANT * CONSTANT * 4);
    }

    #[test]
    fn layers_flatten_through_their_blend_mask() {
        let dir = tempfile::tempdir().unwrap();
        dds(dir.path(), "a_color.dds", 8, [255, 0, 0, 255], "BC1_UNORM");
        dds(dir.path(), "b_color.dds", 8, [0, 0, 255, 255], "BC1_UNORM");
        dds(dir.path(), "mask.dds", 8, [255, 255, 255, 255], "BC4_UNORM");
        let mut mat = material(vec![layer(["a_color.dds", "", "", "", "", "", ""]), layer(["b_color.dds", "", "", "", "", "", ""])]);
        let mut top = mat.layers[1].clone();
        top.uv_stream.scale_u = 40.0;
        mat.layers[1] = top;
        mat.blenders.push(Ce2BlenderPayload {
            mode: 0,
            mask_texture: "mask.dds".into(),
            mask_replacement: None,
            uv_stream: IDENTITY_UV,
            color_channel: 0,
            float_params: [0.5, 0.5, 0.5, 1.0, 1.0],
            bool_params: [true; 8],
        });
        let out = convert(&mat, dir.path(), "Materials/Two.mat", "").unwrap();
        let d = decode(&out, "materials/two_d.dds");
        assert!(d[2] > 200 && d[0] < 40, "a full mask shows the top layer, got {:?}", &d[..3]);
    }

    #[test]
    fn a_detail_layer_changes_only_the_channels_its_blender_names() {
        let dir = tempfile::tempdir().unwrap();
        dds(dir.path(), "coat_color.dds", 8, [200, 20, 20, 255], "BC1_UNORM");
        dds(dir.path(), "coat_rough.dds", 8, [230, 230, 230, 255], "BC4_UNORM");
        dds(dir.path(), "weave_color.dds", 8, [240, 240, 240, 255], "BC1_UNORM");
        dds(dir.path(), "weave_rough.dds", 8, [26, 26, 26, 255], "BC4_UNORM");
        dds(dir.path(), "mask.dds", 8, [255, 255, 255, 255], "BC4_UNORM");
        let mut mat = material(vec![
            layer(["coat_color.dds", "", "", "coat_rough.dds", "", "", ""]),
            layer(["weave_color.dds", "", "", "weave_rough.dds", "", "", ""]),
        ]);
        mat.blenders.push(Ce2BlenderPayload {
            mode: 4,
            mask_texture: "mask.dds".into(),
            mask_replacement: None,
            uv_stream: IDENTITY_UV,
            color_channel: 0,
            float_params: [0.5, 0.5, 0.5, 1.0, 1.0],
            bool_params: [false, false, true, true, true, false, false, false],
        });
        let out = convert(&mat, dir.path(), "Materials/Coat.mat", "").unwrap();
        let (d, s) = (decode(&out, "materials/coat_d.dds"), decode(&out, "materials/coat_s.dds"));
        assert!(d[0] > 150 && d[1] < 60 && d[2] < 60, "the coat keeps its red, got {:?}", &d[..3]);
        assert!(s[1] > 200, "the weave's roughness shows, gloss {}", s[1]);
    }

    #[test]
    fn far_materials_are_small_and_blend_by_the_mean_vertex_colour() {
        let dir = tempfile::tempdir().unwrap();
        let mips = |rel: &str, big: [u8; 4], small: [u8; 4], format: &str| {
            let encode = |w: u32, rgba: [u8; 4]| {
                directxtex_native::encode_dds_rgba8_array(w, w, &[&rgba.repeat((w * w) as usize)], format, false, false).unwrap()
            };
            let (mut file, tail) = (encode(1024, big), encode(512, small));
            let header = if &file[84..88] == b"DX10" { 148 } else { 128 };
            let at = file.len() - (tail.len() - header);
            file[at..].copy_from_slice(&tail[header..]);
            std::fs::write(dir.path().join("textures").join(rel), file).unwrap();
        };
        std::fs::create_dir_all(dir.path().join("textures")).unwrap();
        mips("a_color.dds", [0, 255, 0, 255], [255, 0, 0, 255], "BC1_UNORM");
        mips("b_color.dds", [0, 255, 0, 255], [0, 0, 255, 255], "BC1_UNORM");
        mips("mask.dds", [0, 0, 0, 255], [255, 255, 255, 255], "BC4_UNORM");
        let mut mat = material(vec![layer(["a_color.dds", "", "", "", "", "", ""]), layer(["b_color.dds", "", "", "", "", "", ""])]);
        mat.blenders.push(Ce2BlenderPayload {
            mode: 0,
            mask_texture: "mask.dds".into(),
            mask_replacement: None,
            uv_stream: IDENTITY_UV,
            color_channel: 1,
            float_params: [0.5, 0.5, 0.5, 1.0, 1.0],
            bool_params: [true; 8],
        });
        let baked = |green: f32| {
            let out = convert_far(&mat, dir.path(), "Materials/Two.mat", "Far", [0.0, green, 0.0, 0.0]).unwrap();
            assert_eq!((out.warnings.len(), bgsm(&out).DiffuseTexture.as_str()), (0, "Far/materials/two_d.dds"));
            let texture = out.textures.iter().find(|t| t.path == "textures/Far/materials/two_d.dds").unwrap();
            assert_eq!(directxtex_native::read_dds_probe_bytes(&texture.bytes).unwrap().width, 512);
            decode(&out, "Far/materials/two_d.dds")[..3].to_vec()
        };
        assert!(matches!(baked(0.0)[..], [200..=255, 0..=40, 0..=40]), "{:?}", baked(0.0));
        assert!(matches!(baked(1.0)[..], [0..=40, 0..=40, 200..=255]), "{:?}", baked(1.0));
        assert!(matches!(baked(0.5)[..], [90..=170, 0..=40, 90..=170]), "{:?}", baked(0.5));

        mat.layers.truncate(1);
        mat.blenders.clear();
        let single = convert_far(&mat, dir.path(), "Materials/One.mat", "Far", [1.0; 4]).unwrap();
        assert_eq!(bgsm(&single).DiffuseTexture, "Far/materials/one_d.dds", "a plain colour map is shrunk, not copied");
    }

    #[test]
    fn effect_models_become_bgem_and_glass_reflects() {
        let (dir, mut mat) = fixture();
        mat.surface = Ce2SurfacePayload { effect: true, glass: true, shader_model: "1LayerEffectGlass".into(), ..Default::default() };
        let out = convert(&mat, dir.path(), "Materials/Glass/G.mat", "").unwrap();
        let SfMaterial::Bgem(bgem) = &out.material else { panic!("expected BGEM") };
        assert_eq!(bgem.header.version, 2);
        assert_eq!(bgem.EnvmapTexture, GLASS_CUBEMAP);
        assert_eq!(bgem.BaseTexture, "materials/glass/g_d.dds");
        assert_eq!(bgem.header.alpha_blend_mode0, 1);
        let back = crate::bgem::parse(&out.material.to_bytes()).unwrap();
        assert_eq!(back.NormalTexture.trim_end_matches('\0'), "wall/w_normal.dds");
        assert_eq!(output_material_path("Materials/Glass/G.MAT", true), "Materials/Glass/G.bgem");
    }

    #[test]
    fn copied_colour_maps_get_a_unorm_header_under_the_namespace() {
        let dir = tempfile::tempdir().unwrap();
        dds(dir.path(), "p_color.dds", 8, [90, 90, 90, 255], "BC1_UNORM_SRGB");
        let mat = material(vec![layer(["p_color.dds", "", "", "", "", "", ""])]);
        let out = convert(&mat, dir.path(), "Materials/P.mat", "Ns").unwrap();
        assert_eq!(bgsm(&out).DiffuseTexture, "Ns/p_color.dds");
        let copied = &out.textures.iter().find(|t| t.path == "textures/Ns/p_color.dds").unwrap().bytes;
        assert_eq!(directxtex_native::read_dds_probe_bytes(copied).unwrap().dxgi_format, 71);
    }
}
