//! Target-neutral FO4 -> PBR derivation: what a BGSM says about its surface, and per-texel metalness, roughness and
//! base colour from `_d`/`_s`. Shared by the F4FS BGSM v22 upgrade (`plan`) and the Starfield `.mat` path;
//! AO is [`crate::kernels::normal_map_ao`].

use materials_native::bgsm::BgsmData;

use crate::classify::{ClassHints, MaterialClass, classify_material, envmap_is_metal};
use crate::kernels::{SmoothnessCurve, envmap_metal_mask, spec_metal_mask};

#[derive(Debug, Clone, PartialEq)]
pub struct Fo4Surface {
    pub class: MaterialClass,
    /// BGSM `Smoothness`, the scale FO4 applies to `_s.G`.
    pub smoothness_scalar: f32,
    /// The envmap cube, set only when it names a metal (FO4's only metal signal).
    pub metal_envmap: Option<String>,
    pub envmap_mask_scale: f32,
    pub translucent: bool,
    pub model_space_normals: bool,
}

fn clean(s: &str) -> String {
    s.trim_end_matches('\0').to_string()
}

pub fn describe_bgsm(data: &BgsmData, material_path: &str) -> Fo4Surface {
    let envmap = clean(data.EnvmapTexture.as_deref().unwrap_or(""));
    let class = classify_material(&ClassHints {
        diffuse: &clean(&data.DiffuseTexture),
        root_material: &clean(&data.RootMaterialPath),
        envmap: &envmap,
        material_path,
        skin_tint: data.SkinTint,
        facegen: data.Facegen,
        hair: data.Hair,
        tree: data.Tree,
    });
    let metal = envmap_is_metal(&envmap);
    Fo4Surface {
        class,
        smoothness_scalar: data.Smoothness,
        envmap_mask_scale: if metal { data.header.env_mapping_mask_scale.unwrap_or(1.0) } else { 1.0 },
        metal_envmap: metal.then_some(envmap),
        translucent: class == MaterialClass::Organic && (data.SubsurfaceLighting == Some(true) || data.Tree),
        model_space_normals: data.ModelSpaceNormals,
    }
}

/// Per-texel metalness in [0, 1] for an RGBA8 `_s` (`None` = no `_s`, `pixels` texels).
/// A metal cube makes the envmap share metal (all of it without `_s`); a metal-class material
/// with a detailed `_s` but no metal cube falls back to the `_s.R` ramp; everything else is 0.
pub fn metalness(surface: &Fo4Surface, spec: Option<&[u8]>, flat_gloss: bool, pixels: usize) -> Vec<f32> {
    match spec {
        Some(s) if surface.metal_envmap.is_some() => envmap_metal_mask(s, surface.envmap_mask_scale).collect(),
        None if surface.metal_envmap.is_some() => vec![1.0; pixels],
        Some(s) if surface.class == MaterialClass::Metal && !flat_gloss => spec_metal_mask(s).collect(),
        Some(s) => vec![0.0; s.len() / 4],
        None => vec![0.0; pixels],
    }
}

/// Smoothness of a flat or missing `_s` for [`roughness`]: per-class medians of the reference upgrade of shared FO4
/// assets; Starfield keeps these.
fn flat_smoothness(class: MaterialClass) -> f32 {
    match class {
        MaterialClass::Metal => 0.46,
        MaterialClass::Painted => 0.40,
        MaterialClass::Wood => 0.25,
        MaterialClass::Fabric => 0.19,
        MaterialClass::Stone => 0.21,
        MaterialClass::Organic | MaterialClass::Grass => 0.23,
        MaterialClass::Other => 0.34,
        MaterialClass::Skin => 0.30,
    }
}

/// Roughness bytes (1 - smoothness) from `_s.G` through the linear curve; a flat or missing `_s` takes the class
/// default. The FO76 fit is not applied.
pub fn roughness(surface: &Fo4Surface, spec: Option<&[u8]>, flat_gloss: bool, curve: SmoothnessCurve, pixels: usize) -> Vec<u8> {
    let rough = |smooth: f32| ((1.0 - smooth.clamp(0.0, 1.0)) * 255.0 + 0.5) as u8;
    match spec {
        Some(s) if !flat_gloss => s.as_chunks::<4>().0.iter().map(|px| rough(curve.apply_linear(px[1] as f32 / 255.0))).collect(),
        _ => vec![rough(flat_smoothness(surface.class) * curve.gain); spec.map_or(pixels, |s| s.len() / 4)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface(class: MaterialClass, metal_envmap: Option<&str>) -> Fo4Surface {
        Fo4Surface {
            class,
            smoothness_scalar: 1.0,
            metal_envmap: metal_envmap.map(str::to_string),
            envmap_mask_scale: 1.0,
            translucent: false,
            model_space_normals: false,
        }
    }

    const PLAIN: SmoothnessCurve = SmoothnessCurve { scalar: 1.0, gain: 1.0, knee: None };

    #[test]
    fn metal_cube_makes_the_envmap_share_metal() {
        let s = surface(MaterialClass::Other, Some("shared/cubemaps/metalchrome01cube_e.dds"));
        let spec = [0u8, 255, 0, 255, 128, 255, 0, 255];
        assert_eq!(metalness(&s, Some(&spec), false, 2), vec![0.0, 1.0]);
        assert_eq!(metalness(&s, None, true, 3), vec![1.0; 3], "metal cube without _s is metal everywhere");
    }

    #[test]
    fn metal_class_without_metal_cube_uses_the_spec_ramp_and_others_stay_dielectric() {
        let spec = [242u8, 128, 0, 255, 77, 64, 0, 255];
        assert_eq!(metalness(&surface(MaterialClass::Metal, None), Some(&spec), false, 2), vec![1.0, 0.0]);
        assert_eq!(metalness(&surface(MaterialClass::Metal, None), Some(&spec), true, 2), vec![0.0; 2], "flat _s has no mask");
        assert_eq!(metalness(&surface(MaterialClass::Wood, None), Some(&spec), false, 2), vec![0.0; 2]);
    }

    #[test]
    fn roughness_follows_the_curve_not_a_linear_invert() {
        let s = surface(MaterialClass::Wood, None);
        let spec = [0u8, 204, 0, 255];
        assert_eq!(roughness(&s, Some(&spec), false, PLAIN, 1), vec![51]);
        let half = SmoothnessCurve { scalar: 0.5, ..PLAIN };
        assert_eq!(roughness(&s, Some(&spec), false, half, 1), vec![153], "BGSM Smoothness scales gloss before the invert");
        let flat = roughness(&s, Some(&spec), true, PLAIN, 1);
        assert_eq!(flat, vec![((1.0 - 0.25) * 255.0 + 0.5) as u8], "Starfield keeps the pre-fit wood default");
        assert_eq!(roughness(&s, None, true, PLAIN, 4).len(), 4);
    }

    #[test]
    fn describe_reads_class_metal_cube_and_flags() {
        let mut data = BgsmData {
            DiffuseTexture: "Weapons/Pistol/Pistol_d.dds".into(),
            EnvmapTexture: Some("Shared/Cubemaps/MetalChrome01Cube_e.dds\0".into()),
            Smoothness: 0.8,
            ModelSpaceNormals: true,
            ..Default::default()
        };
        data.header.env_mapping_mask_scale = Some(0.5);
        let s = describe_bgsm(&data, "materials/weapons/pistol.bgsm");
        assert_eq!(s.class, MaterialClass::Metal);
        assert_eq!(s.metal_envmap.as_deref(), Some("Shared/Cubemaps/MetalChrome01Cube_e.dds"));
        assert_eq!(s.envmap_mask_scale, 0.5);
        assert!(s.model_space_normals && !s.translucent);
        data.EnvmapTexture = Some("Shared/Cubemaps/mipblur_DefaultOutside1.dds".into());
        let s = describe_bgsm(&data, "materials/weapons/pistol.bgsm");
        assert_eq!((s.metal_envmap, s.envmap_mask_scale), (None, 1.0));
    }
}
