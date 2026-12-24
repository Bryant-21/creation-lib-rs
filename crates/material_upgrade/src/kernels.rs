//! Per-texel FO4 spec/gloss to BGSM v22+ `_l` / `_r` formulas. Smoothness and metalness are fitted on 5,349 materials at
//! the same path in FO4 and FO76 whose normal maps correlate above 0.7 (one third held out). FO76 keeps dielectric `_d`
//! as FO4 painted it and paints metal sparsely.

/// Dielectric F0; the reference `_r` stores 0.039 in a 4x4 BC4.
pub const DIELECTRIC_F0: f32 = 0.04;
/// Median reference F0 on metal texels of shared assets, grey.
pub const METAL_F0: f32 = 0.25;
/// `_s` whose gloss varies less than this (std, 0..1) is treated as flat/generic.
pub const FLAT_GLOSS_STD: f32 = 0.03;
pub const METAL_MASK_LO: f32 = 0.6;
pub const METAL_MASK_HI: f32 = 0.8;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SmoothnessCurve {
    pub scalar: f32,
    pub gain: f32,
    pub knee: Option<f32>,
}

/// FO76 smoothness at FO4 effective gloss 0.0, 0.1, .. 1.0: binned medians on detailed `_s`. FO76 lifts the matte end
/// and caps high gloss.
const FO76_SMOOTHNESS: [f32; 11] = [0.059, 0.159, 0.251, 0.351, 0.429, 0.512, 0.594, 0.671, 0.694, 0.716, 0.792];

fn fo76_smoothness(gloss: f32) -> f32 {
    let x = gloss.clamp(0.0, 1.0) * 10.0;
    let i = (x as usize).min(9);
    FO76_SMOOTHNESS[i] + (FO76_SMOOTHNESS[i + 1] - FO76_SMOOTHNESS[i]) * (x - i as f32)
}

impl SmoothnessCurve {
    pub fn apply(&self, gloss: f32) -> f32 {
        self.shape(fo76_smoothness(gloss * self.scalar.clamp(0.0, 1.0)))
    }

    /// The effective gloss itself as smoothness, then gain and knee: for targets the FO76 fit was not
    /// measured against (Starfield).
    pub fn apply_linear(&self, gloss: f32) -> f32 {
        self.shape(gloss * self.scalar.clamp(0.0, 1.0))
    }

    fn shape(&self, smoothness: f32) -> f32 {
        let mut value = smoothness * self.gain;
        if let Some(knee) = self.knee {
            if value > knee {
                value = knee + 0.3 * (value - knee);
            }
        }
        value.clamp(0.0, 1.0)
    }
}

fn to_u8(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

fn smoothstep(lo: f32, hi: f32, x: f32) -> f32 {
    let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

pub fn gloss_is_flat(spec_rgba: &[u8]) -> bool {
    let count = spec_rgba.len() / 4;
    if count == 0 {
        return true;
    }
    let (mut sum, mut sum_sq) = (0f64, 0f64);
    for px in spec_rgba.chunks_exact(4) {
        let g = px[1] as f64 / 255.0;
        sum += g;
        sum_sq += g * g;
    }
    let mean = sum / count as f64;
    let var = (sum_sq / count as f64 - mean * mean).max(0.0);
    (var.sqrt() as f32) < FLAT_GLOSS_STD
}

/// `_l` RGBA8: R smoothness, G AO (1), B subsurface, A 255. Written as BC1 the alpha never reaches
/// the shader; written as BC3 for a material that glows without a glow map it is the emissive mask.
pub fn lighting_from_specgloss(spec_rgba: &[u8], curve: SmoothnessCurve, sss: f32) -> Vec<u8> {
    let sss = to_u8(sss);
    let mut out = Vec::with_capacity(spec_rgba.len());
    for px in spec_rgba.chunks_exact(4) {
        out.extend_from_slice(&[to_u8(curve.apply(px[1] as f32 / 255.0)), 255, sss, 255]);
    }
    out
}

pub fn constant_lighting(smoothness: f32, sss: f32, width: u32, height: u32) -> Vec<u8> {
    let px = [to_u8(smoothness), 255, to_u8(sss), 255];
    px.repeat((width * height) as usize)
}

pub fn constant_reflectance(f0: f32, width: u32, height: u32) -> Vec<u8> {
    let v = to_u8(f0);
    [v, v, v, 255].repeat((width * height) as usize)
}

pub fn reflectance_from_mask(mask: impl Iterator<Item = f32>) -> Vec<u8> {
    let mut out = Vec::new();
    for m in mask {
        let v = to_u8(DIELECTRIC_F0 + (METAL_F0 - DIELECTRIC_F0) * m.clamp(0.0, 1.0));
        out.extend_from_slice(&[v, v, v, 255]);
    }
    out
}

/// Linear RGB tint of luminance 1. Neutral ([1,1,1]) means the metal stays grey.
pub type Tint = [f32; 3];
pub const NEUTRAL: Tint = [1.0, 1.0, 1.0];
/// Channel spread below which a cube counts as grey (keeps the one-channel BC4 `_r`);
/// wide enough to absorb the BC1 5:6:5 cast of a grey cube.
const NEUTRAL_SPREAD: f32 = 0.1;

fn srgb_to_linear(v: u8) -> f32 {
    let c = v as f32 / 255.0;
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

fn linear_to_srgb_u8(c: f32) -> u8 {
    let c = c.clamp(0.0, 1.0);
    to_u8(if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 })
}

/// RGB of RGBA8 from sRGB-encoded to linear bytes, alpha kept. The DDS writer takes linear input for a `*_SRGB` target,
/// so an sRGB payload meant for one goes through here first or it is encoded twice.
pub fn srgb_bytes_to_linear(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        for c in &mut px[..3] {
            *c = to_u8(srgb_to_linear(*c));
        }
    }
}

pub fn linear_bytes_to_srgb(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        for c in &mut px[..3] {
            *c = linear_to_srgb_u8(*c as f32 / 255.0);
        }
    }
}

/// FO4 colours metal only through its envmap cube; FO76/F4FS take that colour from `_r` F0.
pub fn cube_tint(cube_rgba: &[u8]) -> Tint {
    let mut sum = [0f64; 3];
    for px in cube_rgba.chunks_exact(4) {
        for c in 0..3 {
            sum[c] += srgb_to_linear(px[c]) as f64;
        }
    }
    let luma = 0.2126 * sum[0] + 0.7152 * sum[1] + 0.0722 * sum[2];
    if luma <= 0.0 {
        return NEUTRAL;
    }
    let tint = sum.map(|s| (s / luma) as f32);
    let (lo, hi) = tint.iter().fold((f32::MAX, f32::MIN), |(lo, hi), &v| (lo.min(v), hi.max(v)));
    if hi - lo < NEUTRAL_SPREAD { NEUTRAL } else { tint }
}

pub fn is_neutral(tint: Tint) -> bool {
    tint == NEUTRAL
}

/// sRGB-encoded bytes of the metal F0 colour, also used to name shared `_r` files.
pub fn tinted_metal_srgb(tint: Tint) -> [u8; 3] {
    tint.map(|t| linear_to_srgb_u8(METAL_F0 * t))
}

/// Coloured F0 (sRGB payload for a BC1_UNORM_SRGB `_r`) from a metal mask in [0,1].
pub fn tinted_reflectance_from_mask(mask: impl Iterator<Item = f32>, tint: Tint) -> Vec<u8> {
    let mut out = Vec::new();
    for m in mask {
        let m = m.clamp(0.0, 1.0);
        let px = tint.map(|t| linear_to_srgb_u8(DIELECTRIC_F0 + (METAL_F0 * t - DIELECTRIC_F0) * m));
        out.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    out
}

/// FO4 tints its envmap by the diffuse texel, so metal F0 takes the hue of cube tint × `_d`
/// (luminance kept at METAL_F0 × mask). `diffuse_rgba` is sRGB-encoded and matches the mask size.
pub fn blended_reflectance_from_mask(mask: impl Iterator<Item = f32>, tint: Tint, diffuse_rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (m, d) in mask.zip(diffuse_rgba.chunks_exact(4)) {
        let m = m.clamp(0.0, 1.0);
        let c = [0, 1, 2].map(|i| tint[i] * srgb_to_linear(d[i]));
        let luma = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
        let hue = if luma > 1e-4 { c.map(|v| v / luma) } else { tint };
        let px = hue.map(|h| linear_to_srgb_u8(DIELECTRIC_F0 + (METAL_F0 * h - DIELECTRIC_F0) * m));
        out.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    out
}

/// Metalness-workflow base colour (sRGB RGBA8, alpha kept): linear lerp from `_d` to the metal F0 colour of
/// [`blended_reflectance_from_mask`].
pub fn metalness_base_color(diffuse_rgba: &[u8], mask: impl Iterator<Item = f32>, tint: Tint) -> Vec<u8> {
    diffuse_rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(mask)
        .flat_map(|(d, m)| {
            let m = m.clamp(0.0, 1.0);
            let lin = [0, 1, 2].map(|i| srgb_to_linear(d[i]));
            let c = [0, 1, 2].map(|i| tint[i] * lin[i]);
            let luma = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
            let hue = if luma > 1e-4 { c.map(|v| v / luma) } else { tint };
            [0, 1, 2].map(|i| linear_to_srgb_u8(lin[i] * (1.0 - m) + METAL_F0 * hue[i] * m)).into_iter().chain([d[3]])
        })
        .collect()
}

pub fn spec_metal_mask(spec_rgba: &[u8]) -> impl Iterator<Item = f32> + '_ {
    spec_rgba
        .chunks_exact(4)
        .map(|px| smoothstep(METAL_MASK_LO, METAL_MASK_HI, px[0] as f32 / 255.0))
}

/// How much envmap FO4 shows per texel (vanilla BSLightingShader, 1.0 = pure envmap):
/// `3 * _s.R * min(sqrt(_s.G - 0.3), 1) * EnvironmentMappingMaskScale`.
pub fn envmap_metal_mask(spec_rgba: &[u8], mask_scale: f32) -> impl Iterator<Item = f32> + '_ {
    spec_rgba.chunks_exact(4).map(move |px| {
        let (spec, gloss) = (px[0] as f32 / 255.0, px[1] as f32 / 255.0);
        (3.0 * spec * (gloss - 0.3).clamp(0.0, 1.0).sqrt().min(1.0) * mask_scale).clamp(0.0, 1.0)
    })
}

/// Fitted FO76 metalness: a logistic over FO4 texels, ramped across p 0.30..0.40.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FittedMetal {
    /// [`MaterialClass::fitted_metal_offset`](crate::classify::MaterialClass::fitted_metal_offset),
    /// plus [`FITTED_METAL_WEAPONS`] for a material under `weapons/`.
    pub bias: f32,
    /// EnvironmentMappingMaskScale of a metal-cube material; `None` without one.
    pub envmap_scale: Option<f32>,
}

pub const FITTED_METAL_WEAPONS: f32 = 0.573;
/// Weight of FO4's envmap share (0..1) on a metal-cube material.
pub const FITTED_METAL_ENVMAP: f32 = 0.562;
const FITTED_METAL_RAMP: (f32, f32) = (0.30, 0.40);

impl FittedMetal {
    fn texel_logit(&self, spec: &[u8], diffuse: &[u8]) -> f32 {
        let (sr, sg) = (spec[0] as f32 / 255.0, spec[1] as f32 / 255.0);
        let lin = [0, 1, 2].map(|i| srgb_to_linear(diffuse[i]));
        let lum = 0.2126 * lin[0] + 0.7152 * lin[1] + 0.0722 * lin[2];
        let (hi, lo) = (lin[0].max(lin[1]).max(lin[2]), lin[0].min(lin[1]).min(lin[2]));
        let sat = if hi > 1e-4 { (hi - lo) / hi } else { 0.0 };
        let envmap = self.envmap_scale.map_or(0.0, |scale| {
            (3.0 * sr * (sg - 0.3).clamp(0.0, 1.0).sqrt().min(1.0) * scale).clamp(0.0, 1.0)
        });
        2.376 * sr + 5.363 * sg - 4.173 * sg * sg - 2.842 * lum - 2.046 * sat + FITTED_METAL_ENVMAP * envmap
    }

    fn ramp(logit: f32) -> f32 {
        smoothstep(FITTED_METAL_RAMP.0, FITTED_METAL_RAMP.1, 1.0 / (1.0 + (-logit).exp()))
    }

    /// Per-texel metal mask from equally sized RGBA8 `_s` and sRGB-encoded `_d`.
    pub fn mask<'a>(&'a self, spec_rgba: &'a [u8], diffuse_rgba: &'a [u8]) -> impl Iterator<Item = f32> + 'a {
        spec_rgba
            .chunks_exact(4)
            .zip(diffuse_rgba.chunks_exact(4))
            .map(|(s, d)| Self::ramp(self.texel_logit(s, d) + self.bias))
    }

    /// Highest logit over the texels. Without `_d` it is an upper bound: every texel over a black
    /// `_d` (the `_d` terms only lower the logit).
    pub fn peak_logit(&self, spec_rgba: &[u8], diffuse_rgba: Option<&[u8]>) -> f32 {
        let black = [0u8, 0, 0, 255];
        let texels = match diffuse_rgba {
            Some(d) => spec_rgba.chunks_exact(4).zip(d.chunks_exact(4)).map(|(s, d)| self.texel_logit(s, d)).fold(f32::MIN, f32::max),
            None => spec_rgba.chunks_exact(4).map(|s| self.texel_logit(s, &black)).fold(f32::MIN, f32::max),
        };
        texels + self.bias
    }

    pub fn is_metal(logit: f32) -> bool {
        Self::ramp(logit) > 0.0
    }
}

/// FO76 keeps this share of FO4's linear `_d` on metal texels (median, 2,271 authored sets); F4FS
/// takes the metal colour from F0 and scales diffuse by 1 - F0.
pub const METAL_DIFFUSE_KEEP: f32 = 0.256;

pub fn darken_metal_diffuse(diffuse_rgba: &[u8], mask: impl Iterator<Item = f32>) -> Vec<u8> {
    diffuse_rgba
        .chunks_exact(4)
        .zip(mask)
        .flat_map(|(px, m)| {
            let keep = 1.0 - (1.0 - METAL_DIFFUSE_KEEP) * m.clamp(0.0, 1.0);
            [0, 1, 2].map(|c| linear_to_srgb_u8(srgb_to_linear(px[c]) * keep)).into_iter().chain([px[3]])
        })
        .collect()
}

pub fn user_metal_mask(mask_rgba: &[u8]) -> impl Iterator<Item = f32> + '_ {
    mask_rgba.chunks_exact(4).map(|px| px[0] as f32 / 255.0)
}

pub fn resize_rgba8(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let (sw_us, sh_us) = (sw as usize, sh as usize);
    let mut out = vec![0u8; (dw * dh * 4) as usize];
    for y in 0..dh as usize {
        let fy = ((y as f32 + 0.5) * sh as f32 / dh as f32 - 0.5).max(0.0);
        let y0 = (fy as usize).min(sh_us - 1);
        let y1 = (y0 + 1).min(sh_us - 1);
        let ty = fy - y0 as f32;
        for x in 0..dw as usize {
            let fx = ((x as f32 + 0.5) * sw as f32 / dw as f32 - 0.5).max(0.0);
            let x0 = (fx as usize).min(sw_us - 1);
            let x1 = (x0 + 1).min(sw_us - 1);
            let tx = fx - x0 as f32;
            for c in 0..4 {
                let at = |xx: usize, yy: usize| src[(yy * sw_us + xx) * 4 + c] as f32;
                let top = at(x0, y0) * (1.0 - tx) + at(x1, y0) * tx;
                let bottom = at(x0, y1) * (1.0 - tx) + at(x1, y1) * tx;
                out[(y * dw as usize + x) * 4 + c] = (top * (1.0 - ty) + bottom * ty + 0.5) as u8;
            }
        }
    }
    out
}

/// Normal-map AO for `_l.G`. FO76's AO is near white with dark crevices that exist only in the high-poly bake, i.e. in `_n`.
/// Fitted on 120 shared FO4/FO76 sets: crevice = height minus its Gaussian blur (radius 6 px per 256 px of texture),
/// standardised per texture, darkened only on the concave side.
pub const CREVICE_SIGMA_AT_256: f32 = 6.0;
pub const CREVICE_STEPS: usize = 8;
pub const CREVICE_DARKEN: f32 = 0.096;

/// h - G_S * h == -integral_0^S G_s * div(slope) * s ds, evaluated as a midpoint sum of blurs.
pub fn crevice_scales(width: u32, height: u32) -> Vec<(f32, f32)> {
    let total = CREVICE_SIGMA_AT_256 * width.max(height) as f32 / 256.0;
    let step = total / CREVICE_STEPS as f32;
    (0..CREVICE_STEPS).map(|k| (k as f32 + 0.5) * step).map(|s| (s, s * step)).collect()
}

pub fn ao_from_crevice_sum(sum: &[f32]) -> Vec<f32> {
    let n = sum.len().max(1) as f64;
    let mean = sum.iter().map(|&v| f64::from(-v)).sum::<f64>() / n;
    let std = (sum.iter().map(|&v| (f64::from(-v) - mean).powi(2)).sum::<f64>() / n).sqrt().max(1e-9);
    sum.iter()
        .map(|&v| {
            let z = ((f64::from(-v) - mean) / std) as f32;
            (1.0 - CREVICE_DARKEN * (-z).max(0.0)).clamp(0.0, 1.0)
        })
        .collect()
}

pub fn normal_map_ao(normal_rgba: &[u8], width: u32, height: u32) -> Result<Vec<f32>, String> {
    let sum = directxtex_native::normal_crevice_gpu(normal_rgba, width, height, &crevice_scales(width, height))?;
    Ok(ao_from_crevice_sum(&sum))
}

/// Raw-terrain lighting layer: R smoothness, G AO 1, B 0, A 0 (no emission).
pub fn terrain_layer_lighting(spec_rgba: Option<&[u8]>, curve: SmoothnessCurve, flat_value: f32, pixels: usize) -> Vec<u8> {
    match spec_rgba {
        Some(spec) => spec
            .chunks_exact(4)
            .flat_map(|px| [to_u8(curve.apply(px[1] as f32 / 255.0)), 255, 0, 0])
            .collect(),
        None => [to_u8(flat_value), 255, 0, 0].repeat(pixels),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::MaterialClass;

    fn spec(r: u8, g: u8, n: usize) -> Vec<u8> {
        [r, g, 0, 255].repeat(n)
    }

    const PLAIN: SmoothnessCurve = SmoothnessCurve { scalar: 1.0, gain: 1.0, knee: None };

    #[test]
    fn lighting_bakes_gloss_times_scalar_with_ao_one_and_opaque_alpha() {
        let out = lighting_from_specgloss(&spec(50, 204, 4), SmoothnessCurve { scalar: 0.5, ..PLAIN }, 0.0);
        assert_eq!(out.len(), 16);
        assert_eq!(out[0], 109, "gloss 0.8 x scalar 0.5 = 0.4 maps to FO76's 0.429");
        assert_eq!(&out[1..4], &[255, 0, 255]);
    }

    #[test]
    fn gain_and_knee_shape_the_curve() {
        assert!((PLAIN.apply(0.0) - 0.059).abs() < 1e-6 && (PLAIN.apply(1.0) - 0.792).abs() < 1e-6);
        assert!((PLAIN.apply(0.55) - (0.512 + 0.594) / 2.0).abs() < 1e-5, "linear between knots");
        assert!((SmoothnessCurve { gain: 1.2, ..PLAIN }.apply(0.5) - 0.512 * 1.2).abs() < 1e-6);
        assert!((SmoothnessCurve { knee: Some(0.5), ..PLAIN }.apply(0.9) - (0.5 + 0.3 * 0.216)).abs() < 1e-5);
        assert_eq!(SmoothnessCurve { gain: 4.0, ..PLAIN }.apply(0.9), 1.0);
        assert_eq!(SmoothnessCurve { scalar: 7.0, ..PLAIN }.apply(0.5), PLAIN.apply(0.5), "scalar is clamped to 1");
    }

    #[test]
    fn fitted_metal_wants_bright_spec_gloss_on_a_dark_grey_diffuse() {
        let weapon_metal = FittedMetal { bias: MaterialClass::Metal.fitted_metal_offset() + FITTED_METAL_WEAPONS, envmap_scale: None };
        let s = [230u8, 160, 0, 255, 20, 160, 0, 255];
        let grey = [60u8, 60, 60, 255].repeat(2);
        let m: Vec<f32> = weapon_metal.mask(&s, &grey).collect();
        assert_eq!(m, vec![1.0, 0.0], "bright _s.R is metal, dark _s.R is not");
        let red = [230u8, 60, 30, 255].repeat(2);
        assert_eq!(weapon_metal.mask(&s, &red).next(), Some(0.0), "a saturated bright _d is paint");
        let wood = FittedMetal { bias: MaterialClass::Wood.fitted_metal_offset(), ..weapon_metal };
        assert_eq!(wood.mask(&s, &grey).next(), Some(0.0));
        assert!(weapon_metal.peak_logit(&s, None) >= weapon_metal.peak_logit(&s, Some(&grey)), "no _d bounds from above");
        assert!(FittedMetal::is_metal(weapon_metal.peak_logit(&s, Some(&grey))));
        assert!(!FittedMetal::is_metal(wood.peak_logit(&s, None)));
        let cube = FittedMetal { envmap_scale: Some(1.0), ..weapon_metal };
        assert!(cube.peak_logit(&s, Some(&grey)) > weapon_metal.peak_logit(&s, Some(&grey)), "a metal cube adds evidence");
    }

    #[test]
    fn metal_mask_ramps_on_spec_red_only() {
        let s: Vec<u8> = [77u8, 179, 242].iter().flat_map(|&r| [r, 128, 0, 255]).collect();
        let f0 = reflectance_from_mask(spec_metal_mask(&s));
        assert_eq!(f0[0], to_u8(DIELECTRIC_F0));
        assert!(f0[4] > f0[0] && f0[4] < to_u8(METAL_F0));
        assert_eq!(f0[8], to_u8(METAL_F0));
        assert_eq!(f0[1], f0[0]);
    }

    #[test]
    fn envmap_mask_follows_the_fo4_shader() {
        let m: Vec<f32> = envmap_metal_mask(&[0, 255, 0, 255, 255, 0, 0, 255, 128, 255, 0, 255, 128, 255, 0, 255], 1.0).collect();
        assert_eq!(&m[..2], &[0.0, 0.0], "no spec or no gloss shows no envmap");
        assert_eq!(m[2], 1.0, "mid spec at full gloss is already pure envmap");
        let half: Vec<f32> = envmap_metal_mask(&[40, 255, 0, 255], 1.0).collect();
        assert!((half[0] - 3.0 * 40.0 / 255.0 * 0.7f32.sqrt()).abs() < 1e-5);
        let scaled: Vec<f32> = envmap_metal_mask(&[40, 255, 0, 255], 0.5).collect();
        assert!((scaled[0] - half[0] * 0.5).abs() < 1e-5);
    }

    fn dent(w: u32) -> Vec<u8> {
        let c = w as f32 / 2.0;
        let r = w as f32 / 6.0;
        let mut out = Vec::new();
        for y in 0..w {
            for x in 0..w {
                let (dx, dy) = (x as f32 + 0.5 - c, y as f32 + 0.5 - c);
                let d2 = dx * dx + dy * dy;
                // h = d^2 - r^2 inside the bowl; the shader reads slope = -(stored n.xy)/nz.
                let (sx, sy) = if d2 < r * r { (2.0 * dx / r, 2.0 * dy / r) } else { (0.0, 0.0) };
                let len = (sx * sx + sy * sy + 1.0).sqrt();
                let (nx, ny) = (-sx / len, -sy / len);
                out.extend_from_slice(&[to_u8(nx * 0.5 + 0.5), to_u8(ny * 0.5 + 0.5), 255, 255]);
            }
        }
        out
    }

    fn crevice_sum_cpu(rgba: &[u8], w: usize, h: usize, scales: &[(f32, f32)]) -> Vec<f32> {
        let slope = |x: usize, y: usize| {
            let px = &rgba[(y * w + x) * 4..];
            let nx = px[0] as f32 / 255.0 * 2.0 - 1.0;
            let ny = px[1] as f32 / 255.0 * 2.0 - 1.0;
            let nz = (1.0 - nx * nx - ny * ny).clamp(1e-4, 1.0).sqrt();
            (-nx / nz, -ny / nz)
        };
        let wrap = |v: i64, n: usize| v.rem_euclid(n as i64) as usize;
        let div: Vec<f32> = (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .map(|(x, y)| {
                let dp = slope(wrap(x as i64 + 1, w), y).0 - slope(wrap(x as i64 - 1, w), y).0;
                let dq = slope(x, wrap(y as i64 + 1, h)).1 - slope(x, wrap(y as i64 - 1, h)).1;
                0.5 * (dp + dq)
            })
            .collect();
        let mut acc = vec![0f32; w * h];
        for &(sigma, weight) in scales {
            let radius = (sigma * 3.0 + 1.0) as i64;
            let g = |i: i64| (-0.5 * (i * i) as f32 / (sigma * sigma)).exp();
            let norm: f32 = (-radius..=radius).map(g).sum();
            let mut tmp = vec![0f32; w * h];
            for y in 0..h {
                for x in 0..w {
                    tmp[y * w + x] = (-radius..=radius).map(|i| g(i) * div[y * w + wrap(x as i64 + i, w)]).sum::<f32>() / norm;
                }
            }
            for y in 0..h {
                for x in 0..w {
                    acc[y * w + x] += weight * (-radius..=radius).map(|i| g(i) * tmp[wrap(y as i64 + i, h) * w + x]).sum::<f32>() / norm;
                }
            }
        }
        acc
    }

    #[test]
    fn gpu_crevice_matches_the_cpu_reference_and_darkens_the_dent() {
        let w = 64u32;
        let normals = dent(w);
        let scales = crevice_scales(w, w);
        let gpu = match directxtex_native::normal_crevice_gpu(&normals, w, w, &scales) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("skipped, no GPU: {err}");
                return;
            }
        };
        let cpu = crevice_sum_cpu(&normals, w as usize, w as usize, &scales);
        let peak = cpu.iter().fold(0f32, |m, v| m.max(v.abs()));
        let worst = gpu.iter().zip(&cpu).fold(0f32, |m, (a, b)| m.max((a - b).abs()));
        assert!(peak > 0.0 && worst < peak * 1e-3, "gpu vs cpu worst {worst}, peak {peak}");

        let ao = ao_from_crevice_sum(&gpu);
        let at = |x: u32, y: u32| ao[(y * w + x) as usize];
        assert_eq!(at(2, 2), 1.0, "flat surface away from the dent stays white");
        assert!(at(w / 2, w / 2) < 0.9, "the bottom of the dent darkens, got {}", at(w / 2, w / 2));
        assert!(ao.iter().all(|&v| (0.0..=1.0).contains(&v)));
    }

    #[test]
    fn blended_f0_takes_the_diffuse_hue_at_metal_brightness() {
        let gold_d = [200u8, 160, 60, 255];
        let grey_d = [128u8, 128, 128, 255];
        let diffuse = [gold_d, grey_d, gold_d].concat();
        let f0 = blended_reflectance_from_mask([1.0, 1.0, 0.0].into_iter(), NEUTRAL, &diffuse);
        assert!(f0[0] > f0[1] && f0[1] > f0[2], "grey cube + gold _d gives gold F0: {:?}", &f0[0..3]);
        assert_eq!(&f0[4..7], &[linear_to_srgb_u8(METAL_F0); 3]);
        assert_eq!(&f0[8..11], &[linear_to_srgb_u8(DIELECTRIC_F0); 3]);
        let warm = blended_reflectance_from_mask([1.0].into_iter(), [1.3, 0.95, 0.6], &gold_d);
        assert!(warm[0] - warm[2] > f0[0] - f0[2], "a warm cube pushes the gold further");
    }

    #[test]
    fn metalness_base_color_lerps_to_the_metal_f0_colour() {
        let d = [200u8, 100, 50, 77].repeat(2);
        let out = metalness_base_color(&d, [0.0, 1.0].into_iter(), NEUTRAL);
        assert_eq!(&out[0..4], &[200, 100, 50, 77], "dielectric texels keep _d");
        let f0 = blended_reflectance_from_mask([1.0].into_iter(), NEUTRAL, &d[..4]);
        assert_eq!(&out[4..7], &f0[0..3], "pure metal takes the F4FS metal F0 colour");
        assert_eq!(out[7], 77, "alpha kept");
    }

    #[test]
    fn cube_tint_keeps_hue_and_greys_stay_grey() {
        let copper = cube_tint(&[89u8, 37, 8, 255].repeat(16));
        assert!(copper[0] > 2.0 && copper[2] < 0.2, "{copper:?}");
        let luma = 0.2126 * copper[0] + 0.7152 * copper[1] + 0.0722 * copper[2];
        assert!((luma - 1.0).abs() < 1e-3);
        assert!(is_neutral(cube_tint(&[93u8, 93, 93, 255].repeat(16))));
        assert!(is_neutral(cube_tint(&[0u8, 0, 0, 255].repeat(4))));
        let px = tinted_reflectance_from_mask([1.0, 0.0].into_iter(), copper);
        assert_eq!(&px[0..3], &tinted_metal_srgb(copper));
        assert!(px[0] > px[1] && px[1] > px[2]);
        assert_eq!(&px[4..7], &[linear_to_srgb_u8(DIELECTRIC_F0); 3]);
        assert_eq!(tinted_metal_srgb(NEUTRAL), [linear_to_srgb_u8(METAL_F0); 3]);
    }

}
