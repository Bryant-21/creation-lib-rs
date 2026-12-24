use crate::error::{MaterialError, Result};
use crate::texture_convert::{
    FO76_DIELECTRIC_F0, FO76_METAL_DIFFUSE_FROM_F0, fo76_metal_weight, fo76_specular_mask,
    srgb_channel_to_linear,
};

#[derive(Debug, Clone, Copy)]
pub struct PbrToSpecGlossParams {
    pub ao_multiplier: f32,
    pub specular_multiplier: f32,
    pub gloss_multiplier: f32,
}

pub struct PbrToSpecGlossBuffers {
    pub diffuse: Vec<f32>,
    pub specular: Vec<f32>,
    pub gloss: Vec<f32>,
}

pub fn convert_buffers(
    albedo_bytes: &[u8],
    metallic_bytes: &[u8],
    roughness_bytes: &[u8],
    ao_bytes: Option<&[u8]>,
    pixel_count: usize,
    params: PbrToSpecGlossParams,
) -> Result<PbrToSpecGlossBuffers> {
    let albedo = read_f32_bytes(albedo_bytes, pixel_count * 3, "albedo")?;
    let metallic = read_f32_bytes(metallic_bytes, pixel_count, "metallic")?;
    let roughness = read_f32_bytes(roughness_bytes, pixel_count, "roughness")?;
    let ao = match ao_bytes {
        Some(bytes) => Some(read_f32_bytes(bytes, pixel_count, "ao")?),
        None => None,
    };

    convert_pixels(
        &albedo,
        &metallic,
        &roughness,
        ao.as_deref(),
        pixel_count,
        params,
    )
}

pub fn convert_pixels(
    albedo: &[f32],
    metallic: &[f32],
    roughness: &[f32],
    ao: Option<&[f32]>,
    pixel_count: usize,
    params: PbrToSpecGlossParams,
) -> Result<PbrToSpecGlossBuffers> {
    let albedo_count = pixel_count
        .checked_mul(3)
        .ok_or_else(|| MaterialError::invalid("albedo buffer is too large"))?;
    for (name, values, expected) in [
        ("albedo", albedo, albedo_count),
        ("metallic", metallic, pixel_count),
        ("roughness", roughness, pixel_count),
    ] {
        if values.len() != expected {
            return Err(MaterialError::invalid(format!(
                "{name} buffer has {} values; expected {expected}",
                values.len()
            )));
        }
    }
    if ao.is_some_and(|values| values.len() != pixel_count) {
        return Err(MaterialError::invalid("ao buffer length mismatch"));
    }
    let mut diffuse = Vec::with_capacity(pixel_count * 3);
    let mut specular = Vec::with_capacity(pixel_count * 3);
    let mut gloss = Vec::with_capacity(pixel_count);

    for idx in 0..pixel_count {
        let albedo_idx = idx * 3;
        let converted = convert_pixel(
            [
                albedo[albedo_idx],
                albedo[albedo_idx + 1],
                albedo[albedo_idx + 2],
            ],
            metallic[idx],
            roughness[idx],
            ao.as_ref().map(|values| values[idx]),
            params,
        );
        diffuse.extend_from_slice(&converted.diffuse);
        specular.extend_from_slice(&converted.specular);
        gloss.push(converted.gloss);
    }

    Ok(PbrToSpecGlossBuffers {
        diffuse,
        specular,
        gloss,
    })
}

pub(crate) struct PbrToSpecGlossPixel {
    pub(crate) diffuse: [f32; 3],
    pub(crate) specular: [f32; 3],
    pub(crate) gloss: f32,
}

/// Metal/roughness to FO4 through the fitted FO76 kernel, texel by texel. `albedo` is sRGB in and out;
/// the split runs in linear light: `_d` = base x (1 - metallic), `_r` F0 = lerp(0.04, base, metallic), `_l.R` = 1 - roughness.
pub(crate) fn convert_pixel(
    albedo: [f32; 3],
    metallic: f32,
    roughness: f32,
    ao: Option<f32>,
    params: PbrToSpecGlossParams,
) -> PbrToSpecGlossPixel {
    let metallic = metallic.clamp(0.0, 1.0);
    let base = albedo.map(|c| srgb_channel_to_linear(c.clamp(0.0, 1.0)));
    let f0 = base.map(|c| FO76_DIELECTRIC_F0 + (c - FO76_DIELECTRIC_F0) * metallic);
    let smoothness = 1.0 - roughness.clamp(0.0, 1.0);
    let metal = fo76_metal_weight(f0);
    // AO multiplies the sRGB `_d`; dielectric `_d` is unchanged.
    let ao_term = match ao {
        Some(value) => (1.0 - params.ao_multiplier) + value.clamp(0.0, 1.0) * params.ao_multiplier,
        None => 1.0,
    };
    let diffuse = std::array::from_fn(|c| {
        let linear = ((base[c] * (1.0 - metallic)).clamp(0.0, 1.0)
            + FO76_METAL_DIFFUSE_FROM_F0 * metal * f0[c])
            .clamp(0.0, 1.0);
        (linear_channel_to_srgb(linear) * ao_term).clamp(0.0, 1.0)
    });

    PbrToSpecGlossPixel {
        diffuse,
        specular: [fo76_specular_mask(f0, smoothness, params.specular_multiplier); 3],
        gloss: (smoothness * params.gloss_multiplier).clamp(0.0, 1.0),
    }
}

fn linear_channel_to_srgb(channel: f32) -> f32 {
    if channel <= 0.003_130_8 {
        channel * 12.92
    } else {
        1.055 * channel.powf(1.0 / 2.4) - 0.055
    }
}

pub fn f32_vec_to_bytes(values: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn read_f32_bytes(bytes: &[u8], expected_len: usize, name: &str) -> Result<Vec<f32>> {
    let expected_bytes = expected_len
        .checked_mul(4)
        .ok_or_else(|| MaterialError::invalid(format!("{name} buffer is too large")))?;
    if bytes.len() != expected_bytes {
        return Err(MaterialError::invalid(format!(
            "{name} buffer has {} bytes; expected {expected_bytes}",
            bytes.len()
        )));
    }

    let mut values = Vec::with_capacity(expected_len);
    for chunk in bytes.chunks_exact(4) {
        values.push(f32::from_le_bytes(
            chunk.try_into().expect("chunks_exact(4) yields 4 bytes"),
        ));
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texture_convert::{TextureConversionParams, fo76_bundle_to_fo4_pixels};

    const PARAMS: PbrToSpecGlossParams =
        PbrToSpecGlossParams { ao_multiplier: 0.5, specular_multiplier: 1.0, gloss_multiplier: 1.0 };

    fn close(actual: f32, expected: f32, what: &str) {
        assert!((actual - expected).abs() < 1e-6, "{what}: expected {expected}, got {actual}");
    }

    #[test]
    fn matches_the_fo76_kernel_fed_the_same_planes() {
        for (albedo, metallic, roughness) in [
            ([0.5, 0.25, 0.75], 0.0, 0.25),
            ([0.95, 0.64, 0.54], 1.0, 0.2),
            ([0.288, 0.282, 0.282], 1.0, 0.44),
            ([0.8, 0.7, 0.3], 0.5, 0.4),
            ([1.0, 1.0, 1.0], 0.3, 0.0),
        ] {
            let px = convert_pixel(albedo, metallic, roughness, None, PARAMS);
            let base = albedo.map(srgb_channel_to_linear);
            let d = base.map(|c| c * (1.0 - metallic));
            let f0 = base.map(|c| 0.04 + (c - 0.04) * metallic);
            let fo76 = fo76_bundle_to_fo4_pixels(
                &[d[0], d[1], d[2], 1.0],
                &[f0[0], f0[1], f0[2], 1.0],
                &[1.0 - roughness, 1.0, 0.0, 0.0],
                1, 1, 1, 1, 1, 1,
                TextureConversionParams::default(),
                false,
            )
            .unwrap();
            for c in 0..3 {
                close(px.diffuse[c], linear_channel_to_srgb(fo76.diffuse[c]), "_d");
            }
            close(px.specular[0], fo76.specgloss[0], "_s.R");
            close(px.gloss, fo76.specgloss[1], "_s.G");
        }
    }

    #[test]
    fn full_metal_gets_a_dark_f0_tinted_diffuse_never_white() {
        let f0 = srgb_channel_to_linear(0.5);
        let grey = convert_pixel([0.5; 3], 1.0, 0.2, None, PARAMS);
        close(grey.diffuse[0], linear_channel_to_srgb(0.33 * f0), "grey metal _d");
        let linear = srgb_channel_to_linear(grey.diffuse[0]);
        assert!((0.05..0.12).contains(&linear), "FO4 metal _d is about 0.1 linear, got {linear}");

        let copper = convert_pixel([0.95, 0.64, 0.54], 1.0, 0.2, None, PARAMS).diffuse.map(srgb_channel_to_linear);
        assert!(copper[0] > copper[1] && copper[1] > copper[2], "F0 tint lost: {copper:?}");
        assert!(copper.iter().all(|c| *c < 0.35), "metal _d near white: {copper:?}");
    }
}
