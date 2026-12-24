use anyhow::{Result, anyhow, ensure};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
use terrain_native::unreal::archive::Index;

pub(super) const NAMES: [&str; 13] = [
    "Ground",
    "Grass",
    "Sand",
    "Pebbles",
    "BurntGround",
    "BurntGrass",
    "BurntSoil",
    "Cliff",
    "Snow",
    "Dirt",
    "WetGrass",
    "Mud",
    "Path",
];
pub(super) type V3 = [f32; 3];
pub(super) fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}
fn sat(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}
fn reciprocal(x: f32) -> f32 {
    1.0 / x
        .abs()
        .max(0.00001)
        .copysign(if x == 0.0 { 1.0 } else { x })
}
pub(super) fn normalize(v: V3) -> V3 {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-10);
    v.map(|x| x / n)
}
pub(super) fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn colour(rgb: V3, control: [f32; 4], tint: [f32; 4]) -> V3 {
    let gray = rgb[0] * 0.3 + rgb[1] * 0.59 + rgb[2] * 0.11;
    std::array::from_fn(|i| {
        let v = mix(rgb[i], gray, 1.0 - control[0]) * control[1] * tint[i];
        if v > 0.0 { v.powf(control[2]) } else { 0.0 }
    })
}
fn remap(value: f32, c: [f32; 4]) -> f32 {
    let t = sat(value * reciprocal(c[3]));
    sat(mix(
        mix(c[0], c[1], t),
        mix(c[2], c[1], sat((1.0 - value) * reciprocal(1.0 - c[3]))),
        t.floor(),
    ))
}

pub(super) struct Texture {
    mips: Vec<(u32, u32, Vec<u8>)>,
    srgb: bool,
}
impl Texture {
    fn sample(&self, uv: [f64; 2], footprint: f64) -> [f32; 4] {
        let lod = (footprint * self.mips[0].0.max(self.mips[0].1) as f64)
            .max(1.0)
            .log2()
            .min((self.mips.len() - 1) as f64);
        let low = lod.floor() as usize;
        let bilinear = |level: usize| {
            let (w, h, pixels) = &self.mips[level];
            let at = [uv[0] * f64::from(*w) - 0.5, uv[1] * f64::from(*h) - 0.5];
            let read = |x: i64, y: i64, c: usize| {
                let i = (y.rem_euclid(i64::from(*h)) as usize * *w as usize
                    + x.rem_euclid(i64::from(*w)) as usize)
                    * 4
                    + c;
                let value = f32::from(pixels[i]) / 255.0;
                if self.srgb && c < 3 {
                    if value <= 0.04045 {
                        value / 12.92
                    } else {
                        ((value + 0.055) / 1.055).powf(2.4)
                    }
                } else {
                    value
                }
            };
            let [x, y] = at.map(|p| p.floor() as i64);
            let [fx, fy] = at.map(|p| (p - p.floor()) as f32);
            std::array::from_fn(|c| {
                mix(
                    mix(read(x, y, c), read(x + 1, y, c), fx),
                    mix(read(x, y + 1, c), read(x + 1, y + 1, c), fx),
                    fy,
                )
            })
        };
        let a: [f32; 4] = bilinear(low);
        let b: [f32; 4] = bilinear((low + 1).min(self.mips.len() - 1));
        std::array::from_fn(|c| mix(a[c], b[c], (lod - low as f64) as f32))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Material {
    pub colour: V3,
    pub normal: V3,
    pub roughness: f32,
    pub specular: f32,
}
impl Material {
    fn neutral() -> Self {
        Self {
            colour: [0.0; 3],
            normal: [0.0, 0.0, 1.0],
            roughness: 0.5,
            specular: 0.5,
        }
    }
    fn scale(self, n: f32) -> Self {
        Self {
            colour: self.colour.map(|v| v * n),
            normal: self.normal.map(|v| v * n),
            roughness: self.roughness * n,
            specular: self.specular * n,
        }
    }
    fn add(self, b: Self) -> Self {
        Self {
            colour: std::array::from_fn(|i| self.colour[i] + b.colour[i]),
            normal: std::array::from_fn(|i| self.normal[i] + b.normal[i]),
            roughness: self.roughness + b.roughness,
            specular: self.specular + b.specular,
        }
    }
    fn blend(self, b: Self, n: f32) -> Self {
        self.scale(1.0 - n).add(b.scale(n))
    }
}
struct Surface {
    height: [f32; 4],
    uv: [f32; 2],
    normal: f32,
    roughness: f32,
    control: [f32; 4],
    tint: [f32; 4],
    specular: f32,
    albedo: Arc<Texture>,
    packed: Arc<Texture>,
}
pub(super) struct Recipe {
    surfaces: Vec<Option<Surface>>,
    p: [[f32; 4]; 18],
    noise: Arc<Texture>,
    pub paint: Vec<String>,
    pub materials: Vec<String>,
}

pub(super) fn read_recipes(index: &Index) -> Result<Vec<Recipe>> {
    let root = &index.metadata["material_recipes"];
    ensure!(
        root["schema"] == "f4fs-external-static-landscape-v1"
            && root["baseline"]["rain_intensity"] == 0
            && root["baseline"]["weather_override"] == 1
            && root["baseline"]["environment_stamp_red"] == 0,
        "Unsupported external terrain material baseline"
    );
    let entries = root["recipes"]
        .as_array()
        .ok_or_else(|| anyhow!("Missing terrain recipes"))?;
    ensure!(
        !entries.is_empty() && entries.len() <= 64,
        "Invalid terrain recipe count"
    );
    let mut cache = BTreeMap::<String, Arc<Texture>>::new();
    let mut texture = |v: &Value| -> Result<Arc<Texture>> {
        let key = serde_json::to_string(v)?;
        if let Some(value) = cache.get(&key) {
            return Ok(value.clone());
        }
        let path = index.texture(v).map_err(anyhow::Error::msg)?;
        let image =
            directxtex_native::read_dds_mips_rgba8_encoded(&path).map_err(anyhow::Error::msg)?;
        ensure!(
            image.width > 0
                && image.height > 0
                && image.width <= 8192
                && image.height <= 8192
                && !image.mips.is_empty(),
            "Invalid terrain texture dimensions"
        );
        ensure!(
            v["width"] == image.width
                && v["height"] == image.height
                && v["mips"] == image.mips.len(),
            "Terrain DDS dimensions differ from metadata"
        );
        let result = Arc::new(Texture {
            mips: image.mips,
            srgb: v["srgb"]
                .as_bool()
                .ok_or_else(|| anyhow!("Missing texture colour space"))?,
        });
        cache.insert(key, result.clone());
        Ok(result)
    };
    let mut identities = std::collections::BTreeSet::new();
    entries
        .iter()
        .map(|entry| {
            let (swamp, path) =
                materials_native::unreal_terrain_textures::landscape_shader_features(
                    entry["shader_hash"].as_str().unwrap_or_default(),
                )
                .ok_or_else(|| anyhow!("Unverified external terrain shader"))?;
            let values = &entry["parameters"];
            let scalar = |name: &str| -> Result<f32> {
                values[name]
                    .as_f64()
                    .filter(|v| v.is_finite() && v.abs() <= 1e12)
                    .map(|v| v as f32)
                    .ok_or_else(|| anyhow!("Invalid terrain scalar {name}"))
            };
            let colour = |name: &str| -> Result<[f32; 4]> {
                let channels = ["R", "G", "B", "A"].map(|c| {
                    values[name][c]
                        .as_f64()
                        .filter(|v| v.is_finite() && v.abs() <= 1e12)
                        .map(|v| v as f32)
                });
                ensure!(
                    channels.iter().all(Option::is_some),
                    "Invalid terrain colour {name}"
                );
                Ok(channels.map(Option::unwrap))
            };
            let surfaces = NAMES
                .iter()
                .enumerate()
                .map(|(i, name)| -> Result<_> {
                    if (4..=6).contains(&i) || (i >= 9 && i <= 11 && !swamp) || (i == 12 && !path) {
                        return Ok(None);
                    }
                    let uv1 = scalar(&format!("{name}_UV1"))?;
                    let uv2 = if (4..=6).contains(&i) {
                        uv1
                    } else {
                        scalar(&format!("{name}_UV2"))?
                    };
                    ensure!(uv1 > 0.0 && uv2 > 0.0, "Invalid terrain UV scale");
                    let albedo = texture(&entry["textures"][format!("{name}_Albedo")])?;
                    let packed = texture(&entry["textures"][format!("{name}_NNRD")])?;
                    ensure!(!packed.srgb, "Terrain NNRD must be linear");
                    Ok(Some(Surface {
                        height: colour(&format!("{name}_HeightContrast"))?,
                        uv: [uv1, uv2],
                        normal: scalar(&format!("{name}_NormalIntensity"))?,
                        roughness: scalar(&format!("{name}_RoughnessIntensity"))?,
                        control: colour(&format!("{name}_AlbedoControl"))?,
                        tint: colour(&format!("{name}_AlbedoTint"))?,
                        specular: scalar(&format!("{name}_Specular"))?,
                        albedo,
                        packed,
                    }))
                })
                .collect::<Result<Vec<_>>>()?;
            let mut p = [[0.0; 4]; 18];
            p[0] = [
                scalar("Fade Distance")?,
                scalar("FallOff Distance")?,
                scalar("TriplanarUV")?,
                scalar("SnowThresholdAlpha")?,
            ];
            p[1] = [
                scalar("SnowThresholdRange")?,
                scalar("MacroVariation_Strength")?,
                scalar("MacroVariation_DarkestTones")?,
                scalar("MacroVariation_Middle+DarkTones")?,
            ];
            p[2] = [
                scalar("MacroVariation_LightTones")?,
                scalar("MacroVariation_UVScaling")?,
                scalar("MacroVariation_1stUVScaling")?,
                scalar("MacroVariation_2ndUVScaling")?,
            ];
            let c = colour("MacroVariation_Color")?;
            p[3] = [scalar("MacroVariation_3rdUVScaling")?, c[0], c[1], c[2]];
            p[4] = [
                scalar("CliffBlendStrength")?,
                scalar("CliffContrastInner")?,
                scalar("CliffContrastOuter")?,
                scalar("CliffDegree")?,
            ];
            p[5] = [
                scalar("CliffMultiplier")?,
                scalar("Snow_ColorMask_Desaturation")?,
                scalar("Snow_ColorMask_Intensity")?,
                scalar("Moss_ColorMask_Desaturation")?,
            ];
            p[6] = colour("Snow_ColorMask_ColorTint")?;
            p[6][3] = scalar("Moss_ColorMask_Intensity")?;
            p[7] = colour("Moss_ColorMask_ColorTint")?;
            p[7][3] = scalar("ShoreUp")?;
            p[8] = [
                scalar("ShoreDown")?,
                scalar("ShoreLineContrast")?,
                scalar("ShoreThreshold")?,
                scalar("ShoreUnderwaterNoiseContrast")?,
            ];
            p[9] = [
                scalar("WetShoreDarkness")?,
                scalar("WetShoreSpecular")?,
                scalar("WetShoreRoughness")?,
                scalar("UnderwaterSpecular")?,
            ];
            p[10] = [
                scalar("FresnelPower")?,
                scalar("FresnelCoreDarkness")?,
                scalar("FresnelEdgeBrightness")?,
                scalar("FadeDistanceFresnel")?,
            ];
            p[11] = [
                scalar("FalloffDistanceFresnel")?,
                if path { 1.0 } else { 0.0 },
                if swamp { 1.0 } else { 0.0 },
                0.0,
            ];
            if path {
                p[12] = colour("PathForest_AlbedoControl")?;
                p[13] = colour("PathForest_AlbedoTint")?;
                p[14] = colour("PathSwamp_AlbedoControl")?;
                p[15] = colour("PathSwamp_AlbedoTint")?;
            }
            if swamp {
                p[16] = colour("PebblesSwamp_AlbedoControl")?;
                p[17] = colour("PebblesSwamp_AlbedoTint")?;
            }
            let paint: Vec<String> = serde_json::from_value(entry["paint_layers"].clone())?;
            let materials: Vec<String> = serde_json::from_value(entry["materials"].clone())?;
            ensure!(
                paint.len() == 10
                    && !materials.is_empty()
                    && materials
                        .iter()
                        .all(|m| !m.is_empty() && identities.insert(m.clone())),
                "Invalid terrain material bindings"
            );
            Ok(Recipe {
                surfaces,
                p,
                paint,
                materials,
                noise: texture(&entry["textures"]["MacroVariation"])?,
            })
        })
        .collect()
}

impl Recipe {
    pub(super) fn shade(
        &self,
        world: [f64; 3],
        layer_uv: [f64; 2],
        basis: [V3; 3],
        paints: [f32; 10],
        footprint: f64,
        local_footprint: f64,
    ) -> Material {
        let p = &self.p;
        let mut noise = [0.0; 3];
        for (i, scale) in [
            0.21340001 * p[2][1] * p[2][2],
            0.053410001 * p[2][1] * p[2][3],
            0.0020000001 * p[2][1] * p[3][0],
        ]
        .into_iter()
        .enumerate()
        {
            noise[i] = self.noise.sample(
                layer_uv.map(|v| v * f64::from(scale)),
                local_footprint * f64::from(scale.abs()),
            )[0];
        }
        let noise = (noise[0] + 0.5) * (noise[1] + 0.5) * (noise[2] + 0.5);
        let t = sat(noise * 1.3333333730697632);
        let macro_value = mix(
            mix(-0.5 + 0.75 * p[1][2], 0.25 + 1.5 * p[1][3], t),
            mix(
                1.0 + 0.75 * p[2][0],
                0.25 + 1.5 * p[1][3],
                sat((1.0 - noise) * 4.0),
            ),
            t.floor(),
        );
        let mut surfaces = [Material::neutral(); 13];
        let mut heights = [0.0; 13];
        for (i, s) in self
            .surfaces
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|s| (i, s)))
        {
            let scale = s.uv.map(|uv| {
                f64::from(
                    (if i == 7 {
                        p[0][2]
                    } else {
                        1.3333333299669903e-5
                    }) * reciprocal(uv),
                )
            });
            let sample = |tex: &Texture, level: usize| {
                tex.sample(
                    [world[0] * scale[level], world[1] * scale[level]],
                    footprint * scale[level].abs(),
                )
            };
            let near = sample(&s.albedo, 0);
            // A static LOD texture uses the fully distant UV branch; burnt surfaces have no far branch.
            let branch = if (4..=6).contains(&i) { 0 } else { 1 };
            let a = if branch == 0 {
                near
            } else {
                sample(&s.albedo, 1)
            };
            let packed = sample(&s.packed, branch);
            let mut rgb = colour([a[0], a[1], a[2]], s.control, s.tint);
            if i != 7 {
                for c in 0..3 {
                    rgb[c] *= mix(1.0, macro_value * p[3][c + 1], p[1][1]);
                }
            }
            surfaces[i] = Material {
                colour: rgb,
                normal: [
                    (packed[0] * 2.0 - 1.0) * s.normal,
                    (packed[1] * 2.0 - 1.0) * s.normal,
                    1.0,
                ],
                roughness: packed[2] * s.roughness,
                specular: s.specular,
            };
            heights[i] = remap(near[3], s.height);
        }
        let path_colour = surfaces[12].colour;
        if p[11][1] > 0.0 {
            surfaces[12].colour = colour(path_colour, p[12], p[13]);
        }
        let mut forest = Material::neutral().scale(0.0);
        let mut swamp = forest;
        let mut fs = 0.0;
        let mut ws = 0.0;
        for layer in 0..6 {
            if layer == 4 && p[11][1] == 0.0 {
                continue;
            }
            let fi = [0, 1, 2, 0, 12, 3][layer];
            let wi = [9, 10, 11, 11, 12, 3][layer];
            let fw = (2.0 * paints[layer] - 1.0 + heights[fi]).clamp(0.0001, 1.0);
            forest = forest.add(surfaces[fi].scale(fw));
            fs += fw;
            if p[11][2] > 0.0 {
                let sw = (2.0 * paints[layer] - 1.0 + heights[wi]).clamp(0.0001, 1.0);
                let mut wet = surfaces[wi];
                if layer == 4 {
                    wet.colour = colour(path_colour, p[14], p[15]);
                }
                if layer == 5 {
                    wet.colour = colour(wet.colour, p[16], p[17]);
                }
                swamp = swamp.add(wet.scale(sw));
                ws += sw;
            }
        }
        let mut result = Material::neutral().blend(forest.scale(1.0 / fs), paints[6]);
        if p[11][2] > 0.0 {
            result = result.blend(swamp.scale(1.0 / ws), paints[7]);
        }
        let world_normal = |n: V3| -> V3 {
            std::array::from_fn(|c| basis[0][c] * n[0] + basis[1][c] * n[1] + basis[2][c] * n[2])
        };
        let cliff_normal = normalize(world_normal([
            surfaces[7].normal[0] * p[4][0],
            surfaces[7].normal[1] * p[4][0],
            1.0,
        ]));
        let t = 0.5 * cliff_normal[2] + 0.5;
        let inner = sat((1.0 + 2.0 * p[4][1]) * t - p[4][1]);
        let slope = 1.0 - (basis[2][2] - 1.0 + p[4][3] * 0.011111111380159855) * p[5][0];
        let mask = sat((1.0 - paints[8]) * sat((1.0 + 2.0 * p[4][2]) * slope - p[4][2]));
        let overlay = if mask >= 0.5 {
            1.0 - 2.0 * (1.0 - t) * (1.0 - mask)
        } else {
            2.0 * t * mask
        };
        let coverage = sat(inner - 1.0 + overlay);
        let cliff = surfaces[7].colour;
        let gray = cliff[0] * 0.3 + cliff[1] * 0.59 + cliff[2] * 0.11;
        let snow: V3 = std::array::from_fn(|c| mix(cliff[c], gray, p[5][1]) * p[6][c]);
        let moss: V3 = std::array::from_fn(|c| mix(cliff[c], gray, p[5][3]) * p[7][c]);
        let inverse = 1.0 - paints[9];
        let snow_mask = sat(
            (if inverse > 0.5099999904632568 && inverse < 1.100000023841858 {
                (0.5 - paints[9]) * 1.6666666269302368
            } else {
                -0.8333333134651184
            }) * p[5][2],
        );
        let moss_mask = sat((paints[9] - 0.5) * 1.6666666269302368 * p[6][3]);
        surfaces[7].colour = std::array::from_fn(|c| {
            cliff[c]
                + mix(
                    (snow[c] - cliff[c]) * snow_mask,
                    (moss[c] - cliff[c]) * moss_mask,
                    moss_mask,
                ) * mix(snow_mask, moss_mask, moss_mask)
        });
        result = result.blend(surfaces[7], coverage).blend(
            surfaces[8],
            sat(1.0 - (1.0 - p[0][3]) * reciprocal(sat(p[1][0]))),
        );
        let up = sat((world[2] as f32 - p[7][3]) * reciprocal(p[8][1]));
        let down = sat((1.0 - world[2] as f32 - p[8][0]) * reciprocal(p[8][1]));
        let band = sat(1.0 - up - down);
        let height = sat(heights[2] * heights[2]);
        let overlay = if band >= 0.5 {
            1.0 - 2.0 * (1.0 - band) * (1.0 - height)
        } else {
            2.0 * band * height
        };
        let shore = sat(sat(1.0 - (1.0 - overlay) * reciprocal(sat(p[8][2])))
            * sat(1.0 - paints[5] * paints[5] * p[8][3]));
        result.colour = result.colour.map(|v| v * mix(1.0, p[9][0], shore));
        result.specular = mix(mix(result.specular, p[9][1], shore), p[9][3], down);
        result.roughness = mix(mix(result.roughness, p[9][2], shore), 1.0, down);
        // shortcut: view-dependent source Fresnel uses a distant overhead bake; move it to the LOD shader for changing views.
        let facing = sat(world_normal(result.normal)[2]);
        let edge = 1.0 - facing;
        let fresnel =
            1.0 - p[10][1] * facing + p[10][2] * if edge > 0.0 { edge.powf(p[10][0]) } else { 0.0 };
        result.colour = result.colour.map(|v| sat(v * fresnel));
        result.roughness = sat(result.roughness);
        result.specular = sat(result.specular);
        let n = normalize(world_normal(normalize(result.normal)));
        result.normal = [n[0], -n[1], n[2]];
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terrain_dds_reader_preserves_encoded_srgb_texels() {
        use directxtex_native::{CP_FLAGS, DDS_FLAGS, DXGI_FORMAT, ScratchImage};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("srgb.dds");
        let mut image = ScratchImage::default();
        image
            .initialize_2d(
                DXGI_FORMAT::DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
                2,
                2,
                1,
                1,
                CP_FLAGS::CP_FLAGS_NONE,
            )
            .unwrap();
        image.pixels_mut().fill(128);
        std::fs::write(
            &path,
            image.save_dds(DDS_FLAGS::DDS_FLAGS_NONE).unwrap().buffer(),
        )
        .unwrap();
        let decoded = directxtex_native::read_dds_mips_rgba8_encoded(&path).unwrap();
        assert_eq!(decoded.mips[0].2[0], 128);
    }
    #[test]
    fn texture_filter_decodes_srgb_before_filtering_and_wraps_negative_uvs() {
        let texture = Texture {
            mips: vec![(2, 1, vec![0, 0, 0, 0, 255, 255, 255, 255])],
            srgb: true,
        };
        assert_eq!(texture.sample([0.0, 0.5], 0.0), [0.5; 4]);
        assert_eq!(texture.sample([-0.25, 0.5], 0.0), [1.0; 4]);
        assert_eq!(remap(0.5, [0.0, 0.5, 1.0, 0.5]), 0.5);
    }
}
