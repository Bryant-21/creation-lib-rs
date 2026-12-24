use crate::error::{MaterialError, Result};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy)]
pub struct TextureConversionParams {
    pub ao_multiplier: f32,
    pub specular_multiplier: f32,
    pub gloss_multiplier: f32,
    pub spec_offset: f32,
    pub preserve_lighting_rgb_for_glow: bool,
}

pub struct Fo76BundleOutputs {
    pub diffuse: Vec<f32>,
    pub specgloss: Vec<f32>,
    pub glow: Option<Vec<f32>>,
}

pub struct StarfieldPbrOutputs {
    pub diffuse: Vec<f32>,
    pub specgloss: Vec<f32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TexturePathInput {
    pub role: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TexturePathOutput {
    pub role: String,
    pub path: PathBuf,
    pub format: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TextureSetPathRequest {
    pub source_game: String,
    pub target_game: String,
    pub inputs: Vec<TexturePathInput>,
    pub outputs: Vec<TexturePathOutput>,
    #[serde(default)]
    pub params: TextureConversionParamsPayload,
    #[serde(default = "default_use_gpu")]
    pub use_gpu: bool,
    #[serde(default)]
    pub gpu_min_pixels: u32,
    /// Whether each image is compressed with DirectXTex's internal thread fan. The `convert_textures` phase sets it false:
    /// it already parallelizes across texture groups, and nesting the two oversubscribes the CPU.
    #[serde(default = "default_parallel_compression")]
    pub parallel_compression: bool,
}

fn default_use_gpu() -> bool {
    true
}

fn default_parallel_compression() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct TextureConversionParamsPayload {
    #[serde(default = "default_ao_multiplier")]
    pub ao_multiplier: f32,
    #[serde(default = "default_specular_multiplier")]
    pub specular_multiplier: f32,
    #[serde(default = "default_gloss_multiplier")]
    pub gloss_multiplier: f32,
    #[serde(default = "default_spec_offset")]
    pub spec_offset: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct TextureSetPathResult {
    pub converted: Vec<TexturePathResultItem>,
    pub skipped: Vec<TexturePathSkipItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TexturePathResultItem {
    pub role: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TexturePathSkipItem {
    pub role: String,
    pub reason: String,
}

fn default_ao_multiplier() -> f32 {
    0.5
}

fn default_specular_multiplier() -> f32 {
    1.0
}

fn default_gloss_multiplier() -> f32 {
    1.0
}

fn default_spec_offset() -> f32 {
    0.8
}

impl Default for TextureConversionParams {
    fn default() -> Self {
        Self {
            ao_multiplier: 0.5,
            specular_multiplier: 1.0,
            gloss_multiplier: 1.0,
            spec_offset: 0.8,
            preserve_lighting_rgb_for_glow: false,
        }
    }
}

impl Default for TextureConversionParamsPayload {
    fn default() -> Self {
        Self {
            ao_multiplier: default_ao_multiplier(),
            specular_multiplier: default_specular_multiplier(),
            gloss_multiplier: default_gloss_multiplier(),
            spec_offset: default_spec_offset(),
        }
    }
}

impl From<TextureConversionParamsPayload> for TextureConversionParams {
    fn from(value: TextureConversionParamsPayload) -> Self {
        Self {
            ao_multiplier: value.ao_multiplier,
            specular_multiplier: value.specular_multiplier,
            gloss_multiplier: value.gloss_multiplier,
            spec_offset: value.spec_offset,
            preserve_lighting_rgb_for_glow: false,
        }
    }
}

pub fn fo76_bundle_to_fo4_buffers(
    diffuse_bytes: &[u8],
    reflectivity_bytes: &[u8],
    lighting_bytes: &[u8],
    width: usize,
    height: usize,
    reflectivity_width: usize,
    reflectivity_height: usize,
    lighting_width: usize,
    lighting_height: usize,
    params: TextureConversionParams,
    emit_lighting_alpha_glow: bool,
) -> Result<Fo76BundleOutputs> {
    let _timer = directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    check_params(params)?;
    let diffuse = read_rgba_f32_bytes(diffuse_bytes, width, height, "diffuse")?;
    let reflectivity = read_rgba_f32_bytes(
        reflectivity_bytes,
        reflectivity_width,
        reflectivity_height,
        "reflectivity",
    )?;
    let lighting =
        read_rgba_f32_bytes(lighting_bytes, lighting_width, lighting_height, "lighting")?;
    fo76_bundle_to_fo4_pixels_with_diffuse(
        Cow::Owned(diffuse),
        &reflectivity,
        &lighting,
        width,
        height,
        reflectivity_width,
        reflectivity_height,
        lighting_width,
        lighting_height,
        params,
        emit_lighting_alpha_glow,
    )
}

pub fn fo76_bundle_to_fo4_pixels(
    diffuse_pixels: &[f32],
    reflectivity_pixels: &[f32],
    lighting_pixels: &[f32],
    width: usize,
    height: usize,
    reflectivity_width: usize,
    reflectivity_height: usize,
    lighting_width: usize,
    lighting_height: usize,
    params: TextureConversionParams,
    emit_lighting_alpha_glow: bool,
) -> Result<Fo76BundleOutputs> {
    fo76_bundle_to_fo4_pixels_with_diffuse(
        Cow::Borrowed(diffuse_pixels), reflectivity_pixels, lighting_pixels, width, height,
        reflectivity_width, reflectivity_height, lighting_width, lighting_height, params,
        emit_lighting_alpha_glow,
    )
}

pub fn fo76_bundle_to_fo4_pixels_with_diffuse(
    diffuse_pixels: Cow<'_, [f32]>,
    reflectivity_pixels: &[f32],
    lighting_pixels: &[f32],
    width: usize,
    height: usize,
    reflectivity_width: usize,
    reflectivity_height: usize,
    lighting_width: usize,
    lighting_height: usize,
    params: TextureConversionParams,
    emit_lighting_alpha_glow: bool,
) -> Result<Fo76BundleOutputs> {
    let _timer =
        directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    check_params(params)?;
    checked_rgba_pixels(&diffuse_pixels, width, height, "diffuse")?;
    let reflectivity_raw = checked_rgba_pixels(
        reflectivity_pixels,
        reflectivity_width,
        reflectivity_height,
        "reflectivity",
    )?;
    let lighting_raw =
        checked_rgba_pixels(lighting_pixels, lighting_width, lighting_height, "lighting")?;
    let reflectivity = resize_rgba_bilinear(
        reflectivity_raw,
        reflectivity_width,
        reflectivity_height,
        width,
        height,
    )?;
    let lighting = resize_rgba_bilinear(
        lighting_raw,
        lighting_width,
        lighting_height,
        width,
        height,
    )?;

    let mut diffuse = diffuse_pixels.into_owned();
    let mut specgloss = vec![0.0; diffuse.len()];
    let mut glow = emit_lighting_alpha_glow.then(|| vec![0.0; diffuse.len()]);

    for idx in 0..pixel_count(width, height)? {
        let i = idx * 4;
        let f0 = [
            reflectivity[i].clamp(0.0, 1.0),
            reflectivity[i + 1].clamp(0.0, 1.0),
            reflectivity[i + 2].clamp(0.0, 1.0),
        ];
        let smoothness = lighting[i].clamp(0.0, 1.0);
        let metal = fo76_metal_weight(f0);
        for c in 0..3 {
            diffuse[i + c] = (diffuse[i + c].clamp(0.0, 1.0)
                + FO76_METAL_DIFFUSE_FROM_F0 * metal * f0[c])
                .clamp(0.0, 1.0);
        }
        diffuse[i + 3] = diffuse[i + 3].clamp(0.0, 1.0);

        specgloss[i] = fo76_specular_mask(f0, smoothness, params.specular_multiplier);
        specgloss[i + 1] = (smoothness * params.gloss_multiplier).clamp(0.0, 1.0);
        specgloss[i + 2] = 0.0;
        specgloss[i + 3] = 1.0;

        if let Some(glow_values) = glow.as_mut() {
            // FO76 stores the emissive mask in `_l` alpha and packed material data in `_l` RGB. Explicitly
            // glow-named textures carry colour in RGB (FO4's coloured `_g` convention), so only they keep it.
            let emissive_mask = lighting[i + 3].clamp(0.0, 1.0);
            if params.preserve_lighting_rgb_for_glow {
                glow_values[i] = lighting[i].clamp(0.0, 1.0) * emissive_mask;
                glow_values[i + 1] = lighting[i + 1].clamp(0.0, 1.0) * emissive_mask;
                glow_values[i + 2] = lighting[i + 2].clamp(0.0, 1.0) * emissive_mask;
            } else {
                glow_values[i] = emissive_mask;
                glow_values[i + 1] = emissive_mask;
                glow_values[i + 2] = emissive_mask;
            }
            glow_values[i + 3] = 1.0;
        }
    }

    Ok(Fo76BundleOutputs {
        diffuse,
        specgloss,
        glow,
    })
}

/// A `_l` with no `_d`/`_r` siblings never reaches `fo76_bundle_to_fo4_buffers`, but the BGSM downgrade still promotes
/// it to the glow slot, so it needs the alpha-derived mask.
pub fn fo76_lighting_to_fo4_glow_buffer(
    lighting_bytes: &[u8],
    width: usize,
    height: usize,
    preserve_lighting_rgb: bool,
) -> Result<Vec<f32>> {
    let _timer = directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let lighting = read_rgba_f32_bytes(lighting_bytes, width, height, "lighting")?;
    fo76_lighting_to_fo4_glow_pixels(&lighting, width, height, preserve_lighting_rgb)
}

pub fn fo76_lighting_to_fo4_glow_pixels(
    lighting_pixels: &[f32],
    width: usize,
    height: usize,
    preserve_lighting_rgb: bool,
) -> Result<Vec<f32>> {
    let _timer =
        directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let lighting = checked_rgba_pixels(lighting_pixels, width, height, "lighting")?;
    let mut glow = vec![0.0; lighting.len()];
    for idx in 0..pixel_count(width, height)? {
        let i = idx * 4;
        let emissive_mask = lighting[i + 3].clamp(0.0, 1.0);
        if preserve_lighting_rgb {
            glow[i] = lighting[i].clamp(0.0, 1.0) * emissive_mask;
            glow[i + 1] = lighting[i + 1].clamp(0.0, 1.0) * emissive_mask;
            glow[i + 2] = lighting[i + 2].clamp(0.0, 1.0) * emissive_mask;
        } else {
            glow[i] = emissive_mask;
            glow[i + 1] = emissive_mask;
            glow[i + 2] = emissive_mask;
        }
        glow[i + 3] = 1.0;
    }
    Ok(glow)
}

#[allow(clippy::too_many_arguments)]
pub fn starfield_pbr_to_fo4_buffers(
    albedo_bytes: &[u8],
    metallic_bytes: &[u8],
    roughness_bytes: &[u8],
    ao_bytes: Option<&[u8]>,
    width: usize,
    height: usize,
    metallic_width: usize,
    metallic_height: usize,
    roughness_width: usize,
    roughness_height: usize,
    ao_width: usize,
    ao_height: usize,
    params: TextureConversionParams,
) -> Result<StarfieldPbrOutputs> {
    let _timer = directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    check_params(params)?;
    let albedo = read_rgba_f32_bytes(albedo_bytes, width, height, "albedo")?;
    let metallic =
        read_rgba_f32_bytes(metallic_bytes, metallic_width, metallic_height, "metallic")?;
    let roughness = read_rgba_f32_bytes(
        roughness_bytes,
        roughness_width,
        roughness_height,
        "roughness",
    )?;
    let ao = ao_bytes
        .map(|bytes| read_rgba_f32_bytes(bytes, ao_width, ao_height, "ao"))
        .transpose()?;
    starfield_pbr_to_fo4_pixels(
        &albedo,
        &metallic,
        &roughness,
        ao.as_deref(),
        width,
        height,
        metallic_width,
        metallic_height,
        roughness_width,
        roughness_height,
        ao_width,
        ao_height,
        params,
    )
}

pub fn starfield_pbr_to_fo4_pixels(
    albedo_pixels: &[f32],
    metallic_pixels: &[f32],
    roughness_pixels: &[f32],
    ao_pixels: Option<&[f32]>,
    width: usize,
    height: usize,
    metallic_width: usize,
    metallic_height: usize,
    roughness_width: usize,
    roughness_height: usize,
    ao_width: usize,
    ao_height: usize,
    params: TextureConversionParams,
) -> Result<StarfieldPbrOutputs> {
    let _timer =
        directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    check_params(params)?;
    let albedo = checked_rgba_pixels(albedo_pixels, width, height, "albedo")?;
    let metallic = resize_rgba_bilinear(
        checked_rgba_pixels(metallic_pixels, metallic_width, metallic_height, "metallic")?,
        metallic_width,
        metallic_height,
        width,
        height,
    )?;
    let roughness = resize_rgba_bilinear(
        checked_rgba_pixels(
            roughness_pixels,
            roughness_width,
            roughness_height,
            "roughness",
        )?,
        roughness_width,
        roughness_height,
        width,
        height,
    )?;
    let ao = match ao_pixels {
        Some(bytes) => Some(resize_rgba_bilinear(
            checked_rgba_pixels(bytes, ao_width, ao_height, "ao")?,
            ao_width,
            ao_height,
            width,
            height,
        )?),
        None => None,
    };

    let albedo_rgb: Vec<f32> = albedo
        .chunks_exact(4)
        .flat_map(|pixel| pixel[..3].iter().copied())
        .collect();
    let metallic_values: Vec<f32> = metallic.chunks_exact(4).map(|pixel| pixel[0]).collect();
    let roughness_values: Vec<f32> = roughness.chunks_exact(4).map(|pixel| pixel[0]).collect();
    let ao_values: Option<Vec<f32>> = ao
        .as_ref()
        .map(|values| values.chunks_exact(4).map(|pixel| pixel[0]).collect());
    let pixel_count = pixel_count(width, height)?;
    let converted = crate::pbr::convert_pixels(
        &albedo_rgb,
        &metallic_values,
        &roughness_values,
        ao_values.as_deref(),
        pixel_count,
        crate::pbr::PbrToSpecGlossParams {
            ao_multiplier: params.ao_multiplier,
            specular_multiplier: params.specular_multiplier,
            gloss_multiplier: params.gloss_multiplier,
        },
    )?;

    let mut diffuse = Vec::with_capacity(pixel_count * 4);
    let mut specgloss = Vec::with_capacity(pixel_count * 4);
    for idx in 0..pixel_count {
        diffuse.extend_from_slice(&converted.diffuse[idx * 3..idx * 3 + 3]);
        diffuse.push(albedo[idx * 4 + 3].clamp(0.0, 1.0));
        specgloss.extend_from_slice(&[converted.specular[idx * 3], converted.gloss[idx], 0.0, 1.0]);
    }

    Ok(StarfieldPbrOutputs { diffuse, specgloss })
}

/// Metal/roughness PBR (glTF, Substance) to FO4 `_d` + `_s` through the fitted FO76 kernel (`pbr::convert_pixel` per
/// texel), for the Starfield path without an AO map. `base_color` is sRGB in and out; encoding before the 8-bit rounding
/// keeps dark texels from banding. Metallic and roughness are read from red.
#[allow(clippy::too_many_arguments)]
pub fn metal_roughness_to_fo4_pixels(
    base_color: &[f32],
    metallic: &[f32],
    roughness: &[f32],
    width: usize,
    height: usize,
    metallic_width: usize,
    metallic_height: usize,
    roughness_width: usize,
    roughness_height: usize,
    params: TextureConversionParams,
) -> Result<Fo76BundleOutputs> {
    let StarfieldPbrOutputs { diffuse, specgloss } = starfield_pbr_to_fo4_pixels(
        base_color,
        metallic,
        roughness,
        None,
        width,
        height,
        metallic_width,
        metallic_height,
        roughness_width,
        roughness_height,
        0,
        0,
        params,
    )?;
    Ok(Fo76BundleOutputs { diffuse, specgloss, glow: None })
}

fn fo4_shader_specgloss(base: [f32; 3], metallic: f32, roughness: f32, ao: f32) -> [f32; 4] {
    // Match the GGX peak to n = 2/r^4 - 2, then invert FO4's n = exp2(10 * G + 1).
    let alpha_sq = roughness.clamp(0.0, 1.0).powi(4).max(1e-8);
    let gloss = ((alpha_sq.recip() - 1.0).max(1.0).log2() * 0.1).min(1.0);

    // Approximates the R vs G trend of vanilla vehicles. Above G = 0.6 the cubemap already grows strongly,
    // so paint stays below polished metal.
    let paint = 0.04 + 0.8 * gloss.min(0.6);
    let neutral = base[0].min(base[1]).min(base[2]).clamp(0.0, 1.0);
    let exposed = metallic.clamp(0.0, 1.0) * neutral;
    // Keep some direct specular in occluded areas. Dividing by the cubemap response
    // instead would saturate rough metal at the shader's G = 0.3 cutoff.
    let specular = (paint + (0.82 - paint) * exposed) * (0.25 + 0.75 * ao.clamp(0.0, 1.0));
    [specular, gloss, 0.0, 1.0]
}

/// FO4 shader response with the same diffuse as the fitted model; scalar maps use R and occlusion affects only specular.
pub fn fo4_shader_pbr_pixels(
    (width, height, base): (usize, usize, &[f32]),
    metallic: (usize, usize, &[f32]),
    roughness: (usize, usize, &[f32]),
    occlusion: Option<(usize, usize, &[f32])>,
) -> Result<Fo76BundleOutputs> {
    let _timer =
        directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let base = checked_rgba_pixels(base, width, height, "base color")?;
    let resize = |(w, h, pixels)| resize_rgba_bilinear(pixels, w, h, width, height);
    let metallic = resize(metallic)?;
    let roughness = resize(roughness)?;
    let occlusion = occlusion.map(resize).transpose()?;
    let params = crate::pbr::PbrToSpecGlossParams {
        ao_multiplier: 0.0,
        specular_multiplier: 1.0,
        gloss_multiplier: 1.0,
    };
    let mut diffuse = Vec::with_capacity(base.len());
    let mut specgloss = Vec::with_capacity(base.len());
    for i in (0..base.len()).step_by(4) {
        let rgb = [base[i], base[i + 1], base[i + 2]];
        let (m, r) = (metallic[i], roughness[i]);
        let ao = occlusion.as_ref().map_or(1.0, |map| map[i]);
        let pixel = crate::pbr::convert_pixel(rgb, m, r, None, params);
        diffuse.extend_from_slice(&pixel.diffuse);
        diffuse.push(base[i + 3].clamp(0.0, 1.0));
        specgloss.extend_from_slice(&fo4_shader_specgloss(rgb, m, r, ao));
    }
    Ok(Fo76BundleOutputs { diffuse, specgloss, glow: None })
}

// FO76 `_r` to FO4 `_s`/`_d` constants, least-squares fitted against Bethesda's own FO4 `_s` and `_d` on 579 texture
// sets both games ship at the same path (see bacup/docs/fo76-to-fo4-material-guide.md).
// `_r` decodes to linear F0: 0.04 on dielectrics, rising on metal.
pub(crate) const FO76_DIELECTRIC_F0: f32 = 0.04;
/// F4FS starts treating F0 as metal at 0.16; FO4's `_d` already brightens from 0.04 up.
const FO76_METAL_F0_FULL: f32 = 0.2;
pub(crate) const FO76_METAL_DIFFUSE_FROM_F0: f32 = 0.33;
const FO4_SPEC_BASE: f32 = 0.098;
const FO4_SPEC_PER_SMOOTHNESS: f32 = 0.444;
const FO4_SPEC_PER_F0: f32 = 0.434;
const FO4_SPEC_F0_SPAN: f32 = 0.24;

fn smoothstep(lo: f32, hi: f32, x: f32) -> f32 {
    let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

pub(crate) fn fo76_metal_weight(f0: [f32; 3]) -> f32 {
    smoothstep(FO76_DIELECTRIC_F0, FO76_METAL_F0_FULL, f0[0].max(f0[1]).max(f0[2]))
}

pub(crate) fn fo76_specular_mask(f0: [f32; 3], smoothness: f32, specular_multiplier: f32) -> f32 {
    let metal = (f0[0].max(f0[1]).max(f0[2]) - FO76_DIELECTRIC_F0).clamp(0.0, FO4_SPEC_F0_SPAN);
    ((FO4_SPEC_BASE + FO4_SPEC_PER_SMOOTHNESS * smoothness + FO4_SPEC_PER_F0 * metal)
        * specular_multiplier)
        .clamp(0.0, 1.0)
}

pub fn fo76_normal_to_fo4_buffer(
    normal_bytes: &[u8],
    width: usize,
    height: usize,
) -> Result<Vec<f32>> {
    let _timer = directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let normal = read_rgba_f32_bytes(normal_bytes, width, height, "normal")?;
    fo76_normal_to_fo4_pixels(&normal, width, height)
}

pub fn fo76_normal_to_fo4_pixels(
    normal_pixels: &[f32],
    width: usize,
    height: usize,
) -> Result<Vec<f32>> {
    let _timer =
        directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let normal = checked_rgba_pixels(normal_pixels, width, height, "normal")?;
    Ok(normal
        .into_iter()
        .map(|value| (value * 0.5 + 0.5).clamp(0.0, 1.0))
        .collect())
}

pub fn fo76_normalized_normal_to_fo4_buffer(
    normal_bytes: &[u8],
    width: usize,
    height: usize,
) -> Result<Vec<f32>> {
    let _timer =
        directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let normal = read_rgba_f32_bytes(normal_bytes, width, height, "normal")?;
    fo76_normalized_normal_to_fo4_pixels(&normal, width, height)
}

pub fn fo76_normalized_normal_to_fo4_pixels(
    normal_pixels: &[f32],
    width: usize,
    height: usize,
) -> Result<Vec<f32>> {
    let _timer =
        directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let mut normal = checked_rgba_pixels(normal_pixels, width, height, "normal")?.to_vec();
    for idx in 0..pixel_count(width, height)? {
        let i = idx * 4;
        normal[i] = normal[i].clamp(0.0, 1.0);
        normal[i + 1] = normal[i + 1].clamp(0.0, 1.0);
        normal[i + 2] = 0.0;
        normal[i + 3] = normal[i + 3].clamp(0.0, 1.0);
    }
    Ok(normal)
}

pub fn fo76_reflectivity_lighting_to_fo4_specgloss_buffers(
    reflectivity_bytes: &[u8],
    lighting_bytes: &[u8],
    width: usize,
    height: usize,
    lighting_width: usize,
    lighting_height: usize,
) -> Result<Vec<f32>> {
    let _timer = directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let reflectivity = read_rgba_f32_bytes(reflectivity_bytes, width, height, "reflectivity")?;
    let lighting =
        read_rgba_f32_bytes(lighting_bytes, lighting_width, lighting_height, "lighting")?;
    fo76_reflectivity_lighting_to_fo4_specgloss_pixels(
        &reflectivity,
        &lighting,
        width,
        height,
        lighting_width,
        lighting_height,
    )
}

pub fn fo76_reflectivity_lighting_to_fo4_specgloss_pixels(
    reflectivity_pixels: &[f32],
    lighting_pixels: &[f32],
    width: usize,
    height: usize,
    lighting_width: usize,
    lighting_height: usize,
) -> Result<Vec<f32>> {
    let _timer =
        directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let reflectivity = checked_rgba_pixels(reflectivity_pixels, width, height, "reflectivity")?;
    let lighting_raw =
        checked_rgba_pixels(lighting_pixels, lighting_width, lighting_height, "lighting")?;
    let lighting = resize_rgba_bilinear(
        lighting_raw,
        lighting_width,
        lighting_height,
        width,
        height,
    )?;
    let mut specgloss = vec![0.0; reflectivity.len()];
    for idx in 0..pixel_count(width, height)? {
        let i = idx * 4;
        let f0 = [
            reflectivity[i].clamp(0.0, 1.0),
            reflectivity[i + 1].clamp(0.0, 1.0),
            reflectivity[i + 2].clamp(0.0, 1.0),
        ];
        let smoothness = lighting[i].clamp(0.0, 1.0);
        specgloss[i] = fo76_specular_mask(f0, smoothness, 1.0);
        specgloss[i + 1] = smoothness;
        specgloss[i + 2] = 0.0;
        specgloss[i + 3] = 1.0;
    }
    Ok(specgloss)
}

pub fn legacy_specular_exponent_to_fo4_smoothness(exponent: f32) -> f32 {
    // FO4's forward and deferred shaders reconstruct n = exp2(10 * s + 1).
    ((exponent.max(2.0).log2() - 1.0) / 10.0).clamp(0.0, 1.0)
}

/// The lit static PS writes `Smoothness * Smoothness * _s.G` to the G-buffer with default wetness controls, so the material
/// value is the root of the gloss the exponent needs. Terrain `_s.G` does not square and keeps
/// [`legacy_specular_exponent_to_fo4_smoothness`].
pub fn legacy_specular_exponent_to_fo4_material_smoothness(exponent: f32) -> f32 {
    legacy_specular_exponent_to_fo4_smoothness(exponent).sqrt()
}

/// Parameters for the Gamebryo/Skyrim to FO4 spec-gloss synthesis. FNV and Skyrim store per-texel specular intensity in
/// the normal map's alpha and cubemap throughput in a `_m`/`_em` mask. FO4 has one channel for both (`_s.R`); `_s.G` is
/// glossiness and `_s.B` is unread.
#[derive(Debug, Clone, Copy)]
pub struct GamebryoSpecParams {
    pub dielectric_baseline: f32,
    /// Tolerance for treating a uniformly opaque alpha as uninformative. 73% of sampled Skyrim normals
    /// are, and would otherwise render fully specular.
    pub alpha_flat_epsilon: f32,
    pub envmask_weight: f32,
    pub gloss_baseline: f32,
    pub specular_multiplier: f32,
}

impl Default for GamebryoSpecParams {
    fn default() -> Self {
        Self {
            dielectric_baseline: 0.22,
            alpha_flat_epsilon: 0.02,
            envmask_weight: 1.0,
            gloss_baseline: 1.0,
            specular_multiplier: 1.0,
        }
    }
}

pub struct GamebryoSpecOutputs {
    pub normal: Vec<f32>,
    pub specgloss: Vec<f32>,
}

pub fn gamebryo_normal_envmask_to_fo4_specgloss_buffers(
    normal_bytes: &[u8],
    envmask_bytes: Option<&[u8]>,
    width: usize,
    height: usize,
    envmask_width: usize,
    envmask_height: usize,
    params: GamebryoSpecParams,
) -> Result<GamebryoSpecOutputs> {
    let _timer = directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let normal = read_rgba_f32_bytes(normal_bytes, width, height, "normal")?;
    let envmask = envmask_bytes
        .map(|bytes| read_rgba_f32_bytes(bytes, envmask_width, envmask_height, "envmask"))
        .transpose()?;
    gamebryo_normal_envmask_to_fo4_specgloss_pixels(
        &normal,
        envmask.as_deref(),
        width,
        height,
        envmask_width,
        envmask_height,
        params,
    )
}

pub fn gamebryo_normal_envmask_to_fo4_specgloss_pixels(
    normal_pixels: &[f32],
    envmask_pixels: Option<&[f32]>,
    width: usize,
    height: usize,
    envmask_width: usize,
    envmask_height: usize,
    params: GamebryoSpecParams,
) -> Result<GamebryoSpecOutputs> {
    let _timer =
        directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let normal = checked_rgba_pixels(normal_pixels, width, height, "normal")?;
    let count = pixel_count(width, height)?;

    let envmask = match envmask_pixels {
        Some(bytes) => {
            let raw = checked_rgba_pixels(bytes, envmask_width, envmask_height, "envmask")?;
            Some(resize_rgba_bilinear(
                raw,
                envmask_width,
                envmask_height,
                width,
                height,
            )?)
        }
        None => None,
    };

    let mut alpha_min = f32::MAX;
    let mut alpha_max = f32::MIN;
    for idx in 0..count {
        let alpha = normal[idx * 4 + 3];
        alpha_min = alpha_min.min(alpha);
        alpha_max = alpha_max.max(alpha);
    }
    let alpha_informative = (alpha_max - alpha_min) > params.alpha_flat_epsilon
        || alpha_min < 1.0 - params.alpha_flat_epsilon;

    let mut normal_out = vec![0.0; normal.len()];
    let mut specgloss = vec![0.0; normal.len()];
    for idx in 0..count {
        let i = idx * 4;
        let spec_base = if alpha_informative {
            normal[i + 3].clamp(0.0, 1.0)
        } else {
            params.dielectric_baseline
        };
        let mask = envmask.as_ref().map_or(0.0, |values| {
            values[i].clamp(0.0, 1.0) * params.envmask_weight
        });

        normal_out[i] = normal[i].clamp(0.0, 1.0);
        normal_out[i + 1] = normal[i + 1].clamp(0.0, 1.0);
        // FO4 reconstructs Z from X and Y, and vanilla BC5 normals decode with blue at ~0 (mean 12.7 over 4000 `_n.dds`).
        // Gamebryo sources carry a real Z in blue, which would read blue instead of FO4's yellow.
        normal_out[i + 2] = 0.0;
        normal_out[i + 3] = 1.0;

        specgloss[i] =
            (spec_base.max(mask).clamp(0.0, 1.0) * params.specular_multiplier).clamp(0.0, 1.0);
        specgloss[i + 1] = params.gloss_baseline.clamp(0.0, 1.0);
        specgloss[i + 2] = 0.0;
        specgloss[i + 3] = 1.0;
    }

    Ok(GamebryoSpecOutputs {
        normal: normal_out,
        specgloss,
    })
}

pub fn passthrough_rgba_buffer(rgba_bytes: &[u8], width: usize, height: usize) -> Result<Vec<f32>> {
    let _timer =
        directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let rgba = read_rgba_f32_bytes(rgba_bytes, width, height, "rgba")?;
    passthrough_rgba_pixels(&rgba, width, height)
}

pub fn passthrough_rgba_pixels(
    rgba_pixels: &[f32],
    width: usize,
    height: usize,
) -> Result<Vec<f32>> {
    let _timer =
        directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    checked_rgba_pixels(rgba_pixels, width, height, "rgba").map(<[f32]>::to_vec)
}

fn input_path<'a>(request: &'a TextureSetPathRequest, role: &str) -> Option<&'a Path> {
    request
        .inputs
        .iter()
        .find(|input| input.role == role)
        .map(|input| input.path.as_path())
}

pub fn is_named_glow_lighting_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().contains("glow"))
}

fn output_for<'a>(request: &'a TextureSetPathRequest, role: &str) -> Option<&'a TexturePathOutput> {
    request.outputs.iter().find(|output| output.role == role)
}

fn push_converted(result: &mut TextureSetPathResult, output: &TexturePathOutput) {
    result.converted.push(TexturePathResultItem {
        role: output.role.clone(),
        path: output.path.to_string_lossy().replace('\\', "/"),
    });
}

/// Keep in sync with the triage in `conversion_native::texture_engine`.
pub fn output_format_for_source(dxgi_format: u32, fallback_format: &str) -> String {
    match dxgi_format {
        71 => "BC1_UNORM",
        72 => "BC1_UNORM_SRGB",
        77 | 98 => "BC7_UNORM",
        78 | 99 => "BC7_UNORM_SRGB",
        28 => "R8G8B8A8_UNORM",
        29 => "R8G8B8A8_UNORM_SRGB",
        80 => "BC4_UNORM",
        83 => "BC5_UNORM",
        61 => "R8_UNORM",
        49 => "R8G8_UNORM",
        _ => fallback_format,
    }
    .to_owned()
}

pub fn output_format_for_role(role: &str, dxgi_format: u32, fallback_format: &str) -> String {
    if role == "specular" {
        return fallback_format.to_owned();
    }
    output_format_for_source(dxgi_format, fallback_format)
}

pub fn output_format_for_path(
    role: &str,
    dxgi_format: u32,
    fallback_format: &str,
    output_path: &Path,
) -> String {
    if matches!(role, "diffuse" | "glow")
        && output_path.components().any(|component| {
            component
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case("effects")
        })
    {
        match dxgi_format {
            77 => return "BC3_UNORM".to_owned(),
            78 => return "BC3_UNORM_SRGB".to_owned(),
            _ => {}
        }
    }
    output_format_for_role(role, dxgi_format, fallback_format)
}

/// FO4 samples light gobos (under `Gobos/` or `GOBO/`) as a linear mask (every vanilla gobo is `BC1_UNORM`), so an sRGB
/// format carried over from FO76 leaves the projected light unmasked.
fn is_light_gobo_path(path: &Path) -> bool {
    path.components().any(|component| {
        let segment = component.as_os_str().to_string_lossy();
        segment.eq_ignore_ascii_case("gobos") || segment.eq_ignore_ascii_case("gobo")
    })
}

fn linear_format_variant(format: &str) -> &str {
    match format {
        "BC1_UNORM_SRGB" => "BC1_UNORM",
        "BC2_UNORM_SRGB" => "BC2_UNORM",
        "BC3_UNORM_SRGB" => "BC3_UNORM",
        "BC7_UNORM_SRGB" => "BC7_UNORM",
        "R8G8B8A8_UNORM_SRGB" => "R8G8B8A8_UNORM",
        other => other,
    }
}

pub(crate) fn srgb_channel_to_linear(channel: f32) -> f32 {
    if channel <= 0.04045 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

fn linearize_rgb_in_place(rgba: &mut [f32]) {
    for pixel in rgba.chunks_mut(4) {
        if pixel.len() < 3 {
            continue;
        }
        pixel[0] = srgb_channel_to_linear(pixel[0]);
        pixel[1] = srgb_channel_to_linear(pixel[1]);
        pixel[2] = srgb_channel_to_linear(pixel[2]);
    }
}

fn output_uses_gpu(
    format: &str,
    width: u32,
    height: u32,
    use_gpu: bool,
    gpu_min_pixels: u32,
) -> bool {
    if !use_gpu || !matches!(format, "BC7_UNORM" | "BC7_UNORM_SRGB") {
        return false;
    }
    u64::from(width) * u64::from(height) >= u64::from(gpu_min_pixels)
}

fn write_float_output(
    output: &TexturePathOutput,
    width: u32,
    height: u32,
    rgba: &[f32],
    format: &str,
    use_gpu: bool,
    gpu_min_pixels: u32,
    parallel_compression: bool,
) -> Result<()> {
    if let Some(parent) = output.path.parent() {
        directxtex_native::profiling::create_dir_all(parent)
            .map_err(|error| MaterialError::runtime(error.to_string()))?;
    }
    let effective_use_gpu = output_uses_gpu(format, width, height, use_gpu, gpu_min_pixels);
    directxtex_native::write_dds_float_rgba_image_gpu(
        output.path.as_path(),
        width,
        height,
        rgba,
        format,
        true,
        parallel_compression,
        effective_use_gpu,
    )
    .map_err(MaterialError::runtime)
}

pub fn convert_texture_set_paths(request: TextureSetPathRequest) -> Result<TextureSetPathResult> {
    if request.source_game == request.target_game {
        return copy_same_game_paths(request);
    }
    if request.source_game == "fo76" && request.target_game == "fo4" {
        return convert_fo76_to_fo4_paths(request);
    }
    Err(MaterialError::invalid(format!(
        "No converter for {} to {}",
        request.source_game, request.target_game
    )))
}

fn copy_same_game_paths(request: TextureSetPathRequest) -> Result<TextureSetPathResult> {
    let mut result = TextureSetPathResult {
        converted: Vec::new(),
        skipped: Vec::new(),
    };
    for input in request.inputs {
        if let Some(output) = request
            .outputs
            .iter()
            .find(|candidate| candidate.role == input.role)
        {
            if let Some(parent) = output.path.parent() {
                directxtex_native::profiling::create_dir_all(parent)
                    .map_err(|error| MaterialError::runtime(error.to_string()))?;
            }
            source_vfs::copy(&input.path, &output.path)
                .map_err(|error| MaterialError::runtime(error.to_string()))?;
            push_converted(&mut result, output);
        } else {
            result.skipped.push(TexturePathSkipItem {
                role: input.role,
                reason: "no matching output path".to_string(),
            });
        }
    }
    Ok(result)
}

// FO76 texture slots do NOT map 1:1 to FO4 (e.g. `_l` lighting is a packed smoothness/AO/SSS/emissive
// map, not FO4 `_g` glow). See `materials/FO76_TEXTURE_FORMATS.md` for the channel reference.
fn convert_fo76_to_fo4_paths(request: TextureSetPathRequest) -> Result<TextureSetPathResult> {
    let mut result = TextureSetPathResult {
        converted: Vec::new(),
        skipped: Vec::new(),
    };
    let mut params: TextureConversionParams = request.params.into();

    let diffuse_path = input_path(&request, "diffuse");
    let reflectivity_path = input_path(&request, "reflectivity");
    let lighting_path = input_path(&request, "lighting");

    if let (Some(diffuse_path), Some(reflectivity_path), Some(lighting_path)) =
        (diffuse_path, reflectivity_path, lighting_path)
    {
        params.preserve_lighting_rgb_for_glow = is_named_glow_lighting_path(lighting_path);
        let diffuse = directxtex_native::read_dds_float_rgba_image(diffuse_path)
            .map_err(MaterialError::runtime)?;
        let reflectivity = directxtex_native::read_dds_float_rgba_image(reflectivity_path)
            .map_err(MaterialError::runtime)?;
        let lighting = directxtex_native::read_dds_float_rgba_image(lighting_path)
            .map_err(MaterialError::runtime)?;
        let outputs = fo76_bundle_to_fo4_pixels_with_diffuse(
            Cow::Owned(diffuse.rgba),
            &reflectivity.rgba,
            &lighting.rgba,
            diffuse.width as usize,
            diffuse.height as usize,
            reflectivity.width as usize,
            reflectivity.height as usize,
            lighting.width as usize,
            lighting.height as usize,
            params,
            output_for(&request, "glow").is_some(),
        )?;

        if let Some(output) = output_for(&request, "diffuse") {
            let format = output_format_for_path(
                &output.role,
                diffuse.dxgi_format,
                &output.format,
                &output.path,
            );
            write_float_output(
                output,
                diffuse.width,
                diffuse.height,
                &outputs.diffuse,
                &format,
                request.use_gpu,
                request.gpu_min_pixels,
                request.parallel_compression,
            )?;
            push_converted(&mut result, output);
        }
        if let Some(output) = output_for(&request, "specular") {
            let format = output_format_for_path(
                &output.role,
                reflectivity.dxgi_format,
                &output.format,
                &output.path,
            );
            write_float_output(
                output,
                diffuse.width,
                diffuse.height,
                &outputs.specgloss,
                &format,
                request.use_gpu,
                request.gpu_min_pixels,
                request.parallel_compression,
            )?;
            push_converted(&mut result, output);
        }
        if let (Some(output), Some(glow)) = (output_for(&request, "glow"), outputs.glow.as_ref()) {
            let format = output_format_for_path(
                &output.role,
                lighting.dxgi_format,
                &output.format,
                &output.path,
            );
            write_float_output(
                output,
                diffuse.width,
                diffuse.height,
                glow,
                &format,
                request.use_gpu,
                request.gpu_min_pixels,
                request.parallel_compression,
            )?;
            push_converted(&mut result, output);
        }
        // The bundle handles diffuse / specular / glow; remaining inputs (notably `normal`) still need per-channel conversion
        // or they are dropped.
        convert_fo76_individual_paths_into(
            &request,
            &mut result,
            &["diffuse", "reflectivity", "lighting"],
        )?;
        return Ok(result);
    }

    if let (Some(reflectivity_path), Some(lighting_path), Some(output)) = (
        reflectivity_path,
        lighting_path,
        output_for(&request, "specular"),
    ) {
        let reflectivity = directxtex_native::read_dds_float_rgba_image(reflectivity_path)
            .map_err(MaterialError::runtime)?;
        let lighting = directxtex_native::read_dds_float_rgba_image(lighting_path)
            .map_err(MaterialError::runtime)?;
        let specgloss = fo76_reflectivity_lighting_to_fo4_specgloss_pixels(
            &reflectivity.rgba,
            &lighting.rgba,
            reflectivity.width as usize,
            reflectivity.height as usize,
            lighting.width as usize,
            lighting.height as usize,
        )?;
        let format = output_format_for_path(
            &output.role,
            reflectivity.dxgi_format,
            &output.format,
            &output.path,
        );
        write_float_output(
            output,
            reflectivity.width,
            reflectivity.height,
            &specgloss,
            &format,
            request.use_gpu,
            request.gpu_min_pixels,
            request.parallel_compression,
        )?;
        push_converted(&mut result, output);
        convert_fo76_individual_paths_into(&request, &mut result, &["reflectivity", "lighting"])?;
        return Ok(result);
    }

    // A lone `_l` bound to the glow slot derives the mask from alpha instead of passing the packed RGB through.
    if let (Some(lighting_path), Some(output)) = (lighting_path, output_for(&request, "glow")) {
        let lighting = directxtex_native::read_dds_float_rgba_image(lighting_path)
            .map_err(MaterialError::runtime)?;
        let glow = fo76_lighting_to_fo4_glow_pixels(
            &lighting.rgba,
            lighting.width as usize,
            lighting.height as usize,
            is_named_glow_lighting_path(lighting_path),
        )?;
        let format = output_format_for_path(
            &output.role,
            lighting.dxgi_format,
            &output.format,
            &output.path,
        );
        write_float_output(
            output,
            lighting.width,
            lighting.height,
            &glow,
            &format,
            request.use_gpu,
            request.gpu_min_pixels,
            request.parallel_compression,
        )?;
        push_converted(&mut result, output);
        convert_fo76_individual_paths_into(&request, &mut result, &["lighting"])?;
        return Ok(result);
    }

    convert_fo76_individual_paths(request)
}

fn convert_fo76_individual_paths(request: TextureSetPathRequest) -> Result<TextureSetPathResult> {
    let mut result = TextureSetPathResult {
        converted: Vec::new(),
        skipped: Vec::new(),
    };
    convert_fo76_individual_paths_into(&request, &mut result, &[])?;
    Ok(result)
}

fn convert_fo76_individual_paths_into(
    request: &TextureSetPathRequest,
    result: &mut TextureSetPathResult,
    skip_roles: &[&str],
) -> Result<()> {
    for input in &request.inputs {
        if skip_roles.iter().any(|role| input.role.as_str() == *role) {
            continue;
        }
        let Some(output_role) = mapped_fo76_output_role(input.role.as_str()) else {
            result.skipped.push(TexturePathSkipItem {
                role: input.role.clone(),
                reason: "unsupported texture role".to_string(),
            });
            continue;
        };
        let Some(output) = output_for(&request, output_role) else {
            result.skipped.push(TexturePathSkipItem {
                role: input.role.clone(),
                reason: "no matching output path".to_string(),
            });
            continue;
        };

        if input.role == "normal"
            && convert_bc5_snorm_normal(
                &input.path,
                output,
                request.use_gpu,
                request.gpu_min_pixels,
                request.parallel_compression,
            )?
        {
            push_converted(result, output);
            continue;
        }
        let image = directxtex_native::read_dds_float_rgba_image(input.path.as_path())
            .map_err(MaterialError::runtime)?;
        convert_fo76_individual_image(
            &input.role,
            output,
            image,
            request.use_gpu,
            request.gpu_min_pixels,
            request.parallel_compression,
        )?;
        push_converted(result, output);
    }
    Ok(())
}

pub fn convert_fo76_individual_image(
    input_role: &str,
    output: &TexturePathOutput,
    image: directxtex_native::DdsRgbaFloatImage,
    use_gpu: bool,
    gpu_min_pixels: u32,
    parallel_compression: bool,
) -> Result<()> {
    let mut rgba = if input_role == "normal" {
        fo76_normalized_normal_to_fo4_pixels(
            &image.rgba,
            image.width as usize,
            image.height as usize,
        )?
    } else {
        passthrough_rgba_pixels(&image.rgba, image.width as usize, image.height as usize)?
    };
    let mut format = output_format_for_path(
        &output.role,
        image.dxgi_format,
        &output.format,
        &output.path,
    );
    if is_light_gobo_path(output.path.as_path()) {
        let linear = linear_format_variant(&format);
        if linear != format {
            linearize_rgb_in_place(&mut rgba);
            format = linear.to_string();
        }
    }
    write_float_output(
        output,
        image.width,
        image.height,
        &rgba,
        &format,
        use_gpu,
        gpu_min_pixels,
        parallel_compression,
    )?;
    Ok(())
}

pub fn convert_bc5_snorm_normal(
    input: &Path,
    output: &TexturePathOutput,
    use_gpu: bool,
    gpu_min_pixels: u32,
    parallel_compression: bool,
) -> Result<bool> {
    let probe = directxtex_native::read_dds_probe(input).map_err(MaterialError::runtime)?;
    if probe.dxgi_format != crate::bc5_snorm::DXGI_FORMAT_BC5_SNORM {
        return Ok(false);
    }
    if probe.is_cubemap || probe.array_size != 1 || probe.depth != 1 {
        return Err(MaterialError::invalid("signed BC5 normal must be a 2D image"));
    }
    let full_mips = directxtex_native::full_mip_count(probe.width, probe.height);
    if probe.width == 0 || probe.height == 0 || probe.mip_levels > full_mips {
        return Err(MaterialError::invalid("invalid signed BC5 normal dimensions/mips"));
    }
    let mut bytes = directxtex_native::profiling::read(input)
        .map_err(|error| MaterialError::runtime(error.to_string()))?;
    let header_size = if bytes.get(84..88) == Some(b"DX10") { 148_usize } else { 128 };
    let mut expected_size = header_size;
    for mip in 0..probe.mip_levels {
        let width = (probe.width >> mip).max(1) as usize;
        let height = (probe.height >> mip).max(1) as usize;
        expected_size = width.div_ceil(4).checked_mul(height.div_ceil(4))
            .and_then(|blocks| blocks.checked_mul(16))
            .and_then(|size| expected_size.checked_add(size))
            .ok_or_else(|| MaterialError::invalid("signed BC5 normal is too large"))?;
    }
    if bytes.len() != expected_size {
        return Err(MaterialError::invalid("signed BC5 normal payload length mismatch"));
    }
    let header_u32 = |offset| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    if header_u32(112) & (0xFE00 | 0x20_0000) != 0
        || header_u32(8) & 0x80_0000 != 0
        || (header_size == 148 && (header_u32(132) != 3 || header_u32(140) != 1))
    {
        return Err(MaterialError::invalid("signed BC5 normal must be a 2D image"));
    }
    if !crate::bc5_snorm::shift_bc5_snorm_dds(&mut bytes)
        .map_err(|error| MaterialError::invalid(error.to_string()))?
    {
        return Err(MaterialError::invalid("unsupported signed BC5 DDS header"));
    }
    let target_format = output_format_for_path(
        &output.role, probe.dxgi_format, &output.format, &output.path,
    );
    if probe.mip_levels == full_mips && target_format == "BC5_UNORM" {
        if let Some(parent) = output.path.parent() {
            directxtex_native::profiling::create_dir_all(parent)
                .map_err(|error| MaterialError::runtime(error.to_string()))?;
        }
        directxtex_native::profiling::write(&output.path, &bytes)
            .map_err(|error| MaterialError::runtime(error.to_string()))?;
    } else {
        let image = directxtex_native::read_dds_rgba_image_bytes(&bytes)
            .map_err(MaterialError::runtime)?;
        convert_fo76_individual_image(
            "normal",
            output,
            directxtex_native::DdsRgbaFloatImage {
                width: image.width,
                height: image.height,
                rgba: image.rgba.into_iter().map(|channel| channel as f32 / 255.0).collect(),
                dxgi_format: probe.dxgi_format,
            },
            use_gpu,
            gpu_min_pixels,
            parallel_compression,
        )?;
    }
    Ok(true)
}

pub fn mapped_fo76_output_role(role: &str) -> Option<&'static str> {
    match role {
        "normal" => Some("normal"),
        "diffuse" => Some("diffuse"),
        "glow" => Some("glow"),
        // Skyrim skin `_sk` residues land here too; FO76 has no such role.
        "subsurface" => Some("subsurface"),
        "reflectivity" | "lighting" => Some("specular"),
        _ => None,
    }
}

pub fn f32_vec_to_bytes(values: &[f32]) -> Vec<u8> {
    let _timer = directxtex_native::profiling::Timer::new(directxtex_native::profiling::Stage::Material);
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn pixel_count(width: usize, height: usize) -> Result<usize> {
    if width == 0 || height == 0 {
        return Err(MaterialError::invalid(
            "texture dimensions must be non-zero",
        ));
    }
    width
        .checked_mul(height)
        .ok_or_else(|| MaterialError::invalid("texture dimensions overflow"))
}

fn expected_rgba_byte_len(width: usize, height: usize) -> Result<usize> {
    pixel_count(width, height)?
        .checked_mul(4)
        .and_then(|value_count| value_count.checked_mul(4))
        .ok_or_else(|| MaterialError::invalid("rgba buffer byte length overflow"))
}

fn checked_rgba_pixels<'a>(
    pixels: &'a [f32],
    width: usize,
    height: usize,
    name: &str,
) -> Result<&'a [f32]> {
    let expected = expected_rgba_byte_len(width, height)? / 4;
    if pixels.len() != expected {
        return Err(MaterialError::invalid(format!(
            "{name} buffer has {} pixel values; expected {expected}",
            pixels.len()
        )));
    }
    Ok(pixels)
}

fn read_rgba_f32_bytes(bytes: &[u8], width: usize, height: usize, name: &str) -> Result<Vec<f32>> {
    let expected = expected_rgba_byte_len(width, height)?;
    if bytes.len() != expected {
        return Err(MaterialError::invalid(format!(
            "{name} buffer has {} bytes; expected {expected}",
            bytes.len()
        )));
    }
    let mut values = Vec::with_capacity(pixel_count(width, height)? * 4);
    for chunk in bytes.chunks_exact(4) {
        values.push(f32::from_le_bytes(
            chunk.try_into().expect("chunks_exact(4) yields 4 bytes"),
        ));
    }
    Ok(values)
}

fn check_params(params: TextureConversionParams) -> Result<()> {
    for (name, value) in [
        ("ao_multiplier", params.ao_multiplier),
        ("specular_multiplier", params.specular_multiplier),
        ("gloss_multiplier", params.gloss_multiplier),
        ("spec_offset", params.spec_offset),
    ] {
        if !value.is_finite() {
            return Err(MaterialError::invalid(format!("{name} must be finite")));
        }
    }
    if params.spec_offset < 0.0 {
        return Err(MaterialError::invalid("spec_offset must be non-negative"));
    }
    Ok(())
}

fn resize_rgba_bilinear(
    rgba: &[f32],
    src_width: usize,
    src_height: usize,
    dst_width: usize,
    dst_height: usize,
) -> Result<Cow<'_, [f32]>> {
    let _ = expected_rgba_byte_len(src_width, src_height)?;
    let _ = expected_rgba_byte_len(dst_width, dst_height)?;
    if rgba.len() != pixel_count(src_width, src_height)? * 4 {
        return Err(MaterialError::invalid(
            "resize input length does not match dimensions",
        ));
    }
    if src_width == dst_width && src_height == dst_height {
        return Ok(Cow::Borrowed(rgba));
    }

    let mut out = vec![0.0; pixel_count(dst_width, dst_height)? * 4];
    let x_scale = if dst_width > 1 {
        (src_width - 1) as f32 / (dst_width - 1) as f32
    } else {
        0.0
    };
    let y_scale = if dst_height > 1 {
        (src_height - 1) as f32 / (dst_height - 1) as f32
    } else {
        0.0
    };

    for y in 0..dst_height {
        let sy = y as f32 * y_scale;
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(src_height - 1);
        let fy = sy - y0 as f32;
        for x in 0..dst_width {
            let sx = x as f32 * x_scale;
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(src_width - 1);
            let fx = sx - x0 as f32;
            for channel in 0..4 {
                let a = rgba[(y0 * src_width + x0) * 4 + channel];
                let b = rgba[(y0 * src_width + x1) * 4 + channel];
                let c = rgba[(y1 * src_width + x0) * 4 + channel];
                let d = rgba[(y1 * src_width + x1) * 4 + channel];
                let top = a + (b - a) * fx;
                let bottom = c + (d - c) * fx;
                out[(y * dst_width + x) * 4 + channel] = top + (bottom - top) * fy;
            }
        }
    }
    Ok(Cow::Owned(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_planes_borrow_and_owned_diffuse_reuses_storage() {
        let diffuse = vec![0.2, 0.4, 0.6, 0.8];
        let reflectivity = [0.04, 0.04, 0.04, 1.0];
        let lighting = [0.5, 0.25, 0.0, 1.0];
        let resized = resize_rgba_bilinear(&reflectivity, 1, 1, 1, 1).unwrap();
        assert!(matches!(resized, Cow::Borrowed(_)));
        assert_eq!(resized.as_ptr(), reflectivity.as_ptr());
        let borrowed = fo76_bundle_to_fo4_pixels(
            &diffuse, &reflectivity, &lighting, 1, 1, 1, 1, 1, 1,
            TextureConversionParams::default(), true,
        ).unwrap();
        let original = diffuse.as_ptr();
        let owned = fo76_bundle_to_fo4_pixels_with_diffuse(
            Cow::Owned(diffuse), &reflectivity, &lighting, 1, 1, 1, 1, 1, 1,
            TextureConversionParams::default(), true,
        ).unwrap();
        assert_eq!(owned.diffuse.as_ptr(), original);
        assert_eq!(owned.diffuse, borrowed.diffuse);
        assert_eq!(owned.specgloss, borrowed.specgloss);
        assert_eq!(owned.glow, borrowed.glow);
    }

    fn rgba_bytes(px: [f32; 4]) -> Vec<u8> {
        f32_vec_to_bytes(&px)
    }

    fn decode_rgba(bytes: Vec<f32>) -> [f32; 4] {
        [bytes[0], bytes[1], bytes[2], bytes[3]]
    }

    fn assert_rgba_close(actual: [f32; 4], expected: [f32; 4]) {
        for channel in 0..4 {
            assert!(
                (actual[channel] - expected[channel]).abs() < 1e-6,
                "channel {channel}: expected {}, got {}",
                expected[channel],
                actual[channel]
            );
        }
    }

    #[test]
    fn fo76_bundle_diffuse_and_specgloss_math() {
        let bundle = |d: [f32; 4], r: [f32; 4], l: [f32; 4]| {
            fo76_bundle_to_fo4_buffers(
                &rgba_bytes(d),
                &rgba_bytes(r),
                &rgba_bytes(l),
                1,
                1,
                1,
                1,
                1,
                1,
                TextureConversionParams::default(),
                false,
            )
            .unwrap()
        };

        // Dielectric (F0 0.04): `_d` passes through and FO76's `_l.G` AO is not folded in. `_s.R` follows smoothness.
        let out = bundle([0.5, 0.25, 0.75, 1.0], [0.04, 0.04, 0.04, 1.0], [0.5, 0.25, 0.0, 1.0]);
        assert_rgba_close(decode_rgba(out.diffuse), [0.5, 0.25, 0.75, 1.0]);
        assert_rgba_close(decode_rgba(out.specgloss), [0.098 + 0.444 * 0.5, 0.5, 0.0, 1.0]);
        assert!(out.glow.is_none());

        // Coloured metal with FO76's black `_d`: FO4 paints the F0 colour into `_d` and raises `_s.R`.
        let out = bundle([0.0, 0.0, 0.0, 1.0], [0.4, 0.25, 0.1, 1.0], [0.5, 1.0, 0.0, 1.0]);
        assert_rgba_close(decode_rgba(out.diffuse), [0.132, 0.0825, 0.033, 1.0]);
        assert_rgba_close(
            decode_rgba(out.specgloss),
            [0.098 + 0.444 * 0.5 + 0.434 * 0.24, 0.5, 0.0, 1.0],
        );

        let out = bundle([0.0, 0.0, 0.0, 1.0], [0.12, 0.12, 0.12, 1.0], [0.0, 1.0, 0.0, 1.0]);
        assert_rgba_close(decode_rgba(out.diffuse), [0.0198, 0.0198, 0.0198, 1.0]);
        assert_rgba_close(decode_rgba(out.specgloss), [0.098 + 0.434 * 0.08, 0.0, 0.0, 1.0]);
    }

    fn metal_roughness(base: [f32; 4], metallic: f32, roughness: f32) -> Fo76BundleOutputs {
        metal_roughness_to_fo4_pixels(
            &base,
            &[metallic, 0.0, 0.0, 1.0],
            &[roughness, 0.0, 0.0, 1.0],
            1, 1, 1, 1, 1, 1,
            TextureConversionParams::default(),
        )
        .unwrap()
    }

    #[test]
    fn fo4_shader_gloss_matches_the_stock_exponent_and_stays_bounded() {
        let sample = |r| fo4_shader_specgloss([0.5; 3], 1.0, r, 1.0);
        assert_eq!(sample(0.0)[1], 1.0);
        assert_eq!(sample(1.0)[1], 0.0);
        assert!((sample(0.5)[1] - (30.0_f32.log2() - 1.0) / 10.0).abs() < 1e-6);
        let mut prev = sample(0.0);
        for step in 1..=255 {
            let pixel = sample(step as f32 / 255.0);
            assert!(pixel[1] <= prev[1]);
            assert!((0.0..1.0).contains(&pixel[0]) && (pixel[0] - prev[0]).abs() < 0.02);
            prev = pixel;
        }
    }

    #[test]
    fn fo4_shader_separates_metal_and_occlusion_without_repainting_diffuse() {
        let base = [0.5, 0.6, 0.7, 0.4];
        let scalar = [0.5; 4];
        let ao = [0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0];
        let out = fo4_shader_pbr_pixels(
            (3, 1, &base.repeat(3)), (1, 1, &scalar), (1, 1, &scalar), Some((2, 1, &ao)),
        ).unwrap();
        assert_eq!(out.diffuse, metal_roughness(base, 0.5, 0.5).diffuse.repeat(3));
        let s = out.specgloss;
        assert!(s[0] < s[4] && s[4] < s[8]);
        assert_eq!((s[1], s[5]), (s[9], s[9]));
        let paint = fo4_shader_specgloss(base[..3].try_into().unwrap(), 0.0, 0.5, 1.0);
        assert!(paint[0] < s[8]);
        assert_eq!(paint[1], s[9]);
    }

    #[test]
    fn fo76_lighting_glow_mask_bundle_orphan_and_named_glow() {
        let out = fo76_bundle_to_fo4_buffers(
            &rgba_bytes([0.1, 0.2, 0.3, 0.4]),
            &rgba_bytes([0.0, 0.0, 0.0, 1.0]),
            // _l = gloss(R) / AO(G) / unused(B) / emissive-mask(A): the RGB is not emissive colour and must not tint the glow.
            &rgba_bytes([0.5, 1.0, 0.0, 0.75]),
            1,
            1,
            1,
            1,
            1,
            1,
            TextureConversionParams::default(),
            true,
        )
        .unwrap();

        assert_eq!(decode_rgba(out.glow.unwrap()), [0.75, 0.75, 0.75, 1.0]);

        let lighting = rgba_bytes([0.5, 1.0, 0.0, 0.75]);
        let orphan = fo76_lighting_to_fo4_glow_buffer(&lighting, 1, 1, false).unwrap();
        assert_eq!(decode_rgba(orphan), [0.75, 0.75, 0.75, 1.0]);

        let bundled = fo76_bundle_to_fo4_buffers(
            &rgba_bytes([0.1, 0.2, 0.3, 0.4]),
            &rgba_bytes([0.0, 0.0, 0.0, 1.0]),
            &lighting,
            1,
            1,
            1,
            1,
            1,
            1,
            TextureConversionParams::default(),
            true,
        )
        .unwrap();
        assert_eq!(
            decode_rgba(fo76_lighting_to_fo4_glow_buffer(&lighting, 1, 1, false).unwrap()),
            decode_rgba(bundled.glow.unwrap()),
            "orphan _l must produce the same glow map the bundle path would"
        );

        // `*_glow_l.dds` is authored with real colour in RGB; the named-glow exception must survive the orphan path too.
        let out = fo76_lighting_to_fo4_glow_buffer(&rgba_bytes([0.5, 1.0, 0.0, 0.75]), 1, 1, true)
            .unwrap();
        assert_rgba_close(decode_rgba(out), [0.375, 0.75, 0.0, 1.0]);

        assert!(is_named_glow_lighting_path(Path::new(
            "Actors/Wendigo/wendigo_glow_l.dds"
        )));
        assert!(!is_named_glow_lighting_path(Path::new(
            "Actors/Wendigo/wendigo_l.dds"
        )));

        let out = fo76_bundle_to_fo4_buffers(
            &rgba_bytes([0.1, 0.2, 0.3, 0.4]),
            &rgba_bytes([0.0, 0.0, 0.0, 1.0]),
            &rgba_bytes([0.5, 1.0, 0.0, 0.75]),
            1,
            1,
            1,
            1,
            1,
            1,
            TextureConversionParams {
                preserve_lighting_rgb_for_glow: true,
                ..TextureConversionParams::default()
            },
            true,
        )
        .unwrap();

        assert_eq!(decode_rgba(out.glow.unwrap()), [0.375, 0.75, 0.0, 1.0]);
    }

    #[test]
    fn path_converter_writes_fo76_bundle_outputs_and_keeps_specgloss_bc5() {
        let dir =
            std::env::temp_dir().join(format!("modbox21_materials_path_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let diffuse = dir.join("armor_d.dds");
        let reflectivity = dir.join("armor_r.dds");
        let lighting = dir.join("armor_l.dds");
        let diffuse_out = dir.join("out").join("armor_d.dds");
        let spec_out = dir.join("out").join("armor_s.dds");
        let glow_out = dir.join("out").join("armor_g.dds");

        let px = |rgba: [u8; 4]| -> Vec<u8> { vec![rgba[0], rgba[1], rgba[2], rgba[3]] };
        directxtex_native::write_dds_rgba_image(
            &diffuse,
            1,
            1,
            &px([255, 0, 0, 255]),
            "R8G8B8A8_UNORM",
            false,
        )
        .unwrap();
        directxtex_native::write_dds_rgba_image(
            &reflectivity,
            1,
            1,
            &px([0, 0, 0, 255]),
            "R8G8B8A8_UNORM",
            false,
        )
        .unwrap();
        directxtex_native::write_dds_rgba_image(
            &lighting,
            1,
            1,
            &px([128, 255, 0, 192]),
            "R8G8B8A8_UNORM",
            false,
        )
        .unwrap();

        let result = convert_texture_set_paths(TextureSetPathRequest {
            source_game: "fo76".to_string(),
            target_game: "fo4".to_string(),
            inputs: vec![
                TexturePathInput {
                    role: "diffuse".to_string(),
                    path: diffuse.clone(),
                },
                TexturePathInput {
                    role: "reflectivity".to_string(),
                    path: reflectivity.clone(),
                },
                TexturePathInput {
                    role: "lighting".to_string(),
                    path: lighting.clone(),
                },
            ],
            outputs: vec![
                TexturePathOutput {
                    role: "diffuse".to_string(),
                    path: diffuse_out.clone(),
                    format: "R8G8B8A8_UNORM".to_string(),
                },
                TexturePathOutput {
                    role: "specular".to_string(),
                    path: spec_out.clone(),
                    format: "R8G8B8A8_UNORM".to_string(),
                },
                TexturePathOutput {
                    role: "glow".to_string(),
                    path: glow_out.clone(),
                    format: "R8G8B8A8_UNORM".to_string(),
                },
            ],
            params: TextureConversionParamsPayload {
                ao_multiplier: 0.5,
                specular_multiplier: 1.0,
                gloss_multiplier: 1.0,
                spec_offset: 0.8,
            },
            use_gpu: false,
            gpu_min_pixels: 0,
            parallel_compression: false,
        })
        .unwrap();

        assert_eq!(result.converted.len(), 3);
        assert!(diffuse_out.exists());
        assert!(spec_out.exists());
        assert!(glow_out.exists());

        std::fs::remove_dir_all(dir).ok();

        let dir = std::env::temp_dir().join(format!(
            "modbox21_materials_spec_bc5_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let diffuse = dir.join("armor_d.dds");
        let reflectivity = dir.join("armor_r.dds");
        let lighting = dir.join("armor_l.dds");
        let spec_out = dir.join("out").join("armor_s.dds");

        directxtex_native::write_dds_rgba_image(
            &diffuse,
            4,
            4,
            &vec![128u8; 4 * 4 * 4],
            "R8G8B8A8_UNORM",
            false,
        )
        .unwrap();
        directxtex_native::write_dds_rgba_image(
            &reflectivity,
            4,
            4,
            &vec![0u8; 4 * 4 * 4],
            "BC4_UNORM",
            false,
        )
        .unwrap();
        directxtex_native::write_dds_rgba_image(
            &lighting,
            4,
            4,
            &vec![128u8; 4 * 4 * 4],
            "R8G8B8A8_UNORM",
            false,
        )
        .unwrap();

        let result = convert_texture_set_paths(TextureSetPathRequest {
            source_game: "fo76".to_string(),
            target_game: "fo4".to_string(),
            inputs: vec![
                TexturePathInput {
                    role: "diffuse".to_string(),
                    path: diffuse,
                },
                TexturePathInput {
                    role: "reflectivity".to_string(),
                    path: reflectivity,
                },
                TexturePathInput {
                    role: "lighting".to_string(),
                    path: lighting,
                },
            ],
            outputs: vec![TexturePathOutput {
                role: "specular".to_string(),
                path: spec_out.clone(),
                format: "BC5_UNORM".to_string(),
            }],
            params: TextureConversionParamsPayload::default(),
            use_gpu: false,
            gpu_min_pixels: 0,
            parallel_compression: false,
        })
        .unwrap();

        assert_eq!(result.converted.len(), 1);
        let image = directxtex_native::read_dds_float_rgba_image(&spec_out).unwrap();
        assert_eq!(image.dxgi_format, 83);
        assert_eq!(image.width, 4);
        assert_eq!(image.height, 4);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fo76_diffuse_output_format_policy() {
        let dir = std::env::temp_dir().join(format!(
            "modbox21_materials_source_formats_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rgba = vec![128u8; 4 * 4 * 4];
        let cases = [
            ("BC1_UNORM", "bc1_linear_d.dds", 71),
            ("BC1_UNORM_SRGB", "bc1_srgb_d.dds", 72),
            ("BC3_UNORM", "bc3_linear_d.dds", 98),
            ("BC3_UNORM_SRGB", "bc3_srgb_d.dds", 99),
            ("BC7_UNORM", "bc7_linear_d.dds", 98),
            ("BC7_UNORM_SRGB", "bc7_srgb_d.dds", 99),
            ("R8G8B8A8_UNORM", "rgba_linear_d.dds", 28),
            ("R8G8B8A8_UNORM_SRGB", "rgba_srgb_d.dds", 29),
        ];

        for (source_format, source_name, expected_dxgi) in cases {
            let source = dir.join(source_name);
            let output = dir.join("out").join(source_name);
            directxtex_native::write_dds_rgba_image(&source, 4, 4, &rgba, source_format, false)
                .unwrap();

            let result = convert_texture_set_paths(TextureSetPathRequest {
                source_game: "fo76".to_string(),
                target_game: "fo4".to_string(),
                inputs: vec![TexturePathInput {
                    role: "diffuse".to_string(),
                    path: source,
                }],
                outputs: vec![TexturePathOutput {
                    role: "diffuse".to_string(),
                    path: output.clone(),
                    format: "BC7_UNORM".to_string(),
                }],
                params: TextureConversionParamsPayload::default(),
                use_gpu: false,
                gpu_min_pixels: 0,
                parallel_compression: false,
            })
            .unwrap_or_else(|error| panic!("{source_format}: {error:?}"));

            assert_eq!(result.converted.len(), 1);
            let image = directxtex_native::read_dds_float_rgba_image(&output).unwrap();
            assert_eq!(image.dxgi_format, expected_dxgi, "{source_format}");
        }

        let _ = std::fs::remove_dir_all(dir);

        let dir = std::env::temp_dir().join(format!(
            "modbox21_materials_effect_bc3_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("SmokeNuke76PuffsTile_d.dds");
        let output = dir
            .join("out")
            .join("Textures")
            .join("Effects")
            .join("SmokeNuke76PuffsTile_d.dds");
        let rgba = vec![128u8; 4 * 4 * 4];
        directxtex_native::write_dds_rgba_image(&source, 4, 4, &rgba, "BC3_UNORM_SRGB", false)
            .unwrap();

        convert_texture_set_paths(TextureSetPathRequest {
            source_game: "fo76".to_string(),
            target_game: "fo4".to_string(),
            inputs: vec![TexturePathInput {
                role: "diffuse".to_string(),
                path: source,
            }],
            outputs: vec![TexturePathOutput {
                role: "diffuse".to_string(),
                path: output.clone(),
                format: "BC7_UNORM".to_string(),
            }],
            params: TextureConversionParamsPayload::default(),
            use_gpu: false,
            gpu_min_pixels: 0,
            parallel_compression: false,
        })
        .unwrap();

        let image = directxtex_native::read_dds_float_rgba_image(&output).unwrap();
        assert_eq!(image.dxgi_format, 78);

        let _ = std::fs::remove_dir_all(dir);

        let dir = std::env::temp_dir().join(format!(
            "modbox21_materials_gobo_linear_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rgba = vec![128u8; 4 * 4 * 4];
        let source = dir.join("hemispheresoft_e.dds");
        let output = dir
            .join("out")
            .join("Textures")
            .join("Effects")
            .join("Gobos")
            .join("hemispheresoft_e.dds");
        directxtex_native::write_dds_rgba_image(&source, 4, 4, &rgba, "BC1_UNORM_SRGB", false)
            .unwrap();

        let result = convert_texture_set_paths(TextureSetPathRequest {
            source_game: "fo76".to_string(),
            target_game: "fo4".to_string(),
            inputs: vec![TexturePathInput {
                role: "diffuse".to_string(),
                path: source,
            }],
            outputs: vec![TexturePathOutput {
                role: "diffuse".to_string(),
                path: output.clone(),
                format: "BC7_UNORM".to_string(),
            }],
            params: TextureConversionParamsPayload::default(),
            use_gpu: false,
            gpu_min_pixels: 0,
            parallel_compression: false,
        })
        .unwrap();

        assert_eq!(result.converted.len(), 1);
        let image = directxtex_native::read_dds_float_rgba_image(&output).unwrap();
        assert_eq!(
            image.dxgi_format, 71,
            "gobo must convert to linear BC1_UNORM (71), got {}",
            image.dxgi_format
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn gamebryo_specular_red_sources() {
        let normal = f32_vec_to_bytes(&[0.5, 0.5, 1.0, 1.0, 0.5, 0.5, 1.0, 1.0]);
        let out = gamebryo_normal_envmask_to_fo4_specgloss_buffers(
            &normal,
            None,
            2,
            1,
            0,
            0,
            GamebryoSpecParams::default(),
        )
        .unwrap();
        assert!((out.specgloss[0] - 0.22).abs() < 1e-6);
        assert!((out.specgloss[4] - 0.22).abs() < 1e-6);

        let normal = f32_vec_to_bytes(&[0.5, 0.5, 1.0, 0.0, 0.5, 0.5, 1.0, 1.0]);
        let out = gamebryo_normal_envmask_to_fo4_specgloss_buffers(
            &normal,
            None,
            2,
            1,
            0,
            0,
            GamebryoSpecParams::default(),
        )
        .unwrap();
        assert!((out.specgloss[0] - 0.0).abs() < 1e-6);
        assert!((out.specgloss[4] - 1.0).abs() < 1e-6);

        let normal = f32_vec_to_bytes(&[0.5, 0.5, 1.0, 0.0, 0.5, 0.5, 1.0, 1.0]);
        let mask = f32_vec_to_bytes(&[0.6, 0.6, 0.6, 1.0, 0.1, 0.1, 0.1, 1.0]);
        let out = gamebryo_normal_envmask_to_fo4_specgloss_buffers(
            &normal,
            Some(&mask),
            2,
            1,
            2,
            1,
            GamebryoSpecParams::default(),
        )
        .unwrap();
        assert!(
            (out.specgloss[0] - 0.6).abs() < 1e-6,
            "mask should win texel 0"
        );
        assert!(
            (out.specgloss[4] - 1.0).abs() < 1e-6,
            "alpha should win texel 1"
        );

        let normal = f32_vec_to_bytes(&[0.5, 0.5, 1.0, 0.0, 0.5, 0.5, 1.0, 0.0]);
        let mask = f32_vec_to_bytes(&[0.75, 0.75, 0.75, 1.0]);
        let out = gamebryo_normal_envmask_to_fo4_specgloss_buffers(
            &normal,
            Some(&mask),
            2,
            1,
            1,
            1,
            GamebryoSpecParams::default(),
        )
        .unwrap();
        assert!((out.specgloss[0] - 0.75).abs() < 1e-6);
        assert!((out.specgloss[4] - 0.75).abs() < 1e-6);
    }

    #[test]
    fn material_smoothness_squares_back_to_the_source_exponent() {
        for exponent in [2.0, 10.0, 15.0, 30.0, 50.0, 80.0, 128.0, 2048.0] {
            let s = legacy_specular_exponent_to_fo4_material_smoothness(exponent);
            assert!(((10.0 * s * s + 1.0).exp2() - exponent).abs() < 0.001, "{exponent}");
        }
        // Glossiness 15 reaches the G-buffer as 0.2907, not 0.0845.
        let s = legacy_specular_exponent_to_fo4_material_smoothness(15.0);
        assert!((s - 0.5391).abs() < 0.0002, "{s}");
        assert!((s * s - 0.2907).abs() < 0.0002);
    }

    #[test]
    fn gamebryo_channel_layout_and_gloss_baseline() {
        // Tangent-space (blue ~1.0) and object-space terrain (green ~1.0, blue mid) sources both keep R and G
        // and lose blue: FO4 reconstructs Z, and its own normals decode with blue at ~0.
        let normal = f32_vec_to_bytes(&[0.5, 0.5, 0.99, 0.4, 0.48, 0.95, 0.48, 0.4]);
        let out = gamebryo_normal_envmask_to_fo4_specgloss_buffers(
            &normal,
            None,
            2,
            1,
            0,
            0,
            GamebryoSpecParams::default(),
        )
        .unwrap();

        assert!((out.normal[0] - 0.5).abs() < 1e-6);
        assert!((out.normal[1] - 0.5).abs() < 1e-6);
        assert_eq!(out.normal[2], 0.0, "tangent-space blue must be dropped");
        assert_eq!(out.normal[3], 1.0);

        assert!((out.normal[4] - 0.48).abs() < 1e-6);
        assert!(
            (out.normal[5] - 0.95).abs() < 1e-6,
            "terrain green survives"
        );
        assert_eq!(out.normal[6], 0.0, "object-space blue must be dropped too");

        let normal = f32_vec_to_bytes(&[0.25, 0.75, 1.0, 0.4, 0.25, 0.75, 1.0, 0.9]);
        let out = gamebryo_normal_envmask_to_fo4_specgloss_buffers(
            &normal,
            None,
            2,
            1,
            0,
            0,
            GamebryoSpecParams::default(),
        )
        .unwrap();
        for idx in 0..2 {
            let i = idx * 4;
            assert_eq!(out.specgloss[i + 2], 0.0, "blue must be zero");
            assert_eq!(out.specgloss[i + 3], 1.0, "alpha must be opaque");
            assert_eq!(out.specgloss[i + 1], 1.0, "material supplies the gloss scalar");
            assert_eq!(out.normal[i + 3], 1.0, "normal alpha must be discarded");
        }
        assert!((out.normal[0] - 0.25).abs() < 1e-6);
        assert!((out.normal[1] - 0.75).abs() < 1e-6);

        let normal = f32_vec_to_bytes(&[0.5, 0.5, 1.0, 0.5, 0.5, 0.5, 1.0, 0.5]);
        let params = GamebryoSpecParams {
            gloss_baseline: 0.1,
            ..GamebryoSpecParams::default()
        };
        let out =
            gamebryo_normal_envmask_to_fo4_specgloss_buffers(&normal, None, 2, 1, 0, 0, params)
                .unwrap();
        assert!((out.specgloss[1] - 0.1).abs() < 1e-6);
        assert!((out.specgloss[5] - 0.1).abs() < 1e-6);
    }

}

#[cfg(test)]
mod float_tests;
