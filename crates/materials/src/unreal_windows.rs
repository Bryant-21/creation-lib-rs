//! Oblivion's layered window materials: tinted glass with iron, wood and grime blended over it by masks, usually in the
//! second UV set. The stack is baked to one texture set, which the mesh samples with the masks' UV set.
use crate::unreal::{linear_to_srgb, mix, overlay, srgb_to_linear, top_mip_rgba};
use directxtex_native::{CP_FLAGS, DXGI_FORMAT, ScratchImage, TEX_FILTER_FLAGS};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{array::from_fn, collections::{BTreeMap, BTreeSet}};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Some masks cover a whole building kit at 6144 texels.
const MAX_SIZE: usize = 2048;

/// What a surface or grime blend may bind: the inputs read here, and those that only steer the dropped night glow.
const BLEND_INPUTS: [&str; 13] = ["Channel", "Blend_Amount", "Blend_Mask_Contrast", "Blend_Mask_Power", "Blend_Mask_Opacity", "Dirt_Mask_Contrast",
    "Dirt_Mask_Power", "Dirt_Mask_Opacity", "Dirt_Color_A", "Dirt_ORM_A", "Emissive_Blending", "EmissiveBlend_Amount", "MaskedEmissive_Intensity"];

#[derive(Deserialize, Serialize)]
pub(super) struct Window {
    glass: Glass,
    layers: Vec<Layer>,
}

#[derive(Deserialize, Serialize)]
struct Glass {
    color: [f32; 3],
    roughness: f32,
    metallic: f32,
    dirt_color: [f32; 3],
    dirt_roughness: f32,
    dirt_range: [f32; 2],
    dirt_intensity: f32,
}

#[derive(Deserialize, Serialize)]
struct Layer {
    mask: String,
    channel: usize,
    contrast: f32,
    power: f32,
    opacity: f32,
    paint: Paint,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Paint {
    Surface { color: String, packed: String, tint: [f32; 3], tint_amount: f32, multiply: f32, desaturation: f32, roughness: [f32; 2], levels: [f32; 4], metallic: [f32; 2] },
    Grime { color: [f32; 3], amount: f32, overlay: bool, roughness: f32, metallic: f32 },
}

pub fn handles(payload: &Value) -> bool {
    let binds = |list: &str, name: &str| payload["compiled_parameters"][0][list].as_array().into_iter().flatten().map(|p| &p["ParameterInfo"])
        .any(|info| info["Association"] == "LayerParameter" && info["Index"] == 0 && info["Name"] == name);
    binds("numeric_parameters", "Glass_Color") && binds("texture_parameters", "Dirt Map")
}

struct Bindings<'a> {
    numeric: BTreeMap<(&'a str, i64, &'a str), &'a Value>,
    textures: BTreeMap<(&'a str, i64, &'a str), &'a Value>,
}

impl<'a> Bindings<'a> {
    fn read(resource: &'a Value) -> Result<Self> {
        let list = |list: &str, value: &'static str| resource[list].as_array().ok_or("Missing compiled window bindings")?.iter().map(|p| {
            let info = &p["ParameterInfo"];
            Ok::<_, &str>(((info["Association"].as_str().ok_or("Missing association")?, info["Index"].as_i64().ok_or("Missing index")?,
                info["Name"].as_str().ok_or("Missing parameter name")?), &p[value]))
        }).collect::<std::result::Result<_, _>>();
        Ok(Self { numeric: list("numeric_parameters", "Value")?, textures: list("texture_parameters", "texture")? })
    }

    fn optional(&self, association: &'static str, index: i64, name: &'static str) -> Result<Option<f32>> {
        self.numeric.get(&(association, index, name)).map(|v| v.as_f64().map(|v| v as f32).filter(|v| v.is_finite())
            .ok_or_else(|| format!("Invalid window scalar {name}").into())).transpose()
    }

    fn scalar(&self, association: &'static str, index: i64, name: &'static str) -> Result<f32> {
        self.optional(association, index, name)?.ok_or_else(|| format!("Missing window parameter: {name}").into())
    }

    fn color(&self, association: &'static str, index: i64, name: &'static str) -> Result<Option<[f32; 3]>> {
        Ok(self.numeric.get(&(association, index, name)).map(|v| crate::unreal_masked::vector(v)).transpose()?.map(|v| [v[0], v[1], v[2]]))
    }

    fn texture(&self, index: i64, name: &'static str, srgb: bool) -> Result<Option<Value>> {
        let Some(&texture) = self.textures.get(&("LayerParameter", index, name)) else { return Ok(None) };
        if texture["status"] != "exported" || texture["srgb"] != srgb {
            return Err(format!("Unavailable window texture or incorrect color space: {name}").into());
        }
        let _: super::unreal::Texture = serde_json::from_value(texture.clone())?;
        Ok(Some(texture.clone()))
    }
}

pub fn normalize_export(export: &Value) -> Result<Value> {
    let payload = &export["payload"];
    let resources = payload["compiled_parameters"].as_array().filter(|r| !r.is_empty()).ok_or("Missing effective compiled parameters")?;
    if resources.iter().any(|r| r["numeric_parameters"] != resources[0]["numeric_parameters"] || r["texture_parameters"] != resources[0]["texture_parameters"]) {
        return Err("Quality levels disagree on the window layers".into());
    }
    let bound = Bindings::read(&resources[0])?;
    let chain: Vec<&Value> = std::iter::once(&payload["material"]).chain(payload["parents"].as_array().into_iter().flatten()).map(|m| &m["Properties"]).collect();
    let statics = chain.iter().map(|p| &p["StaticParametersRuntime"]).find(|s| s["MaterialLayers"]["Layers"].is_array()).ok_or("Window material has no layer list")?;
    let switches: BTreeSet<_> = statics["StaticSwitchParameters"].as_array().into_iter().flatten()
        .filter(|s| s["ParameterInfo"]["Association"] == "EMaterialParameterAssociation::BlendParameter" && s["Value"] == true)
        .filter_map(|s| Some((s["ParameterInfo"]["Index"].as_i64()?, s["ParameterInfo"]["Name"].as_str()?))).collect();
    let mut textures = Map::new();
    let mut masks: Vec<String> = Vec::new();
    let mut layers = Vec::new();
    for (blend, function) in statics["MaterialLayers"]["Blends"].as_array().into_iter().flatten().enumerate() {
        let blend = blend as i64;
        let layer = blend + 1;
        let function = function["ObjectName"].as_str().and_then(|name| name.split('\'').nth(1)).unwrap_or("(none)");
        let prefix = match function {
            "MLB_Window_Parallax" => continue,
            "MLB_AddMask" => {
                let key = format!("mask{layer}");
                textures.insert(key.clone(), bound.texture(layer, "Blendmask", false)?.ok_or("Window mask layer binds no texture")?);
                masks.push(key);
                continue;
            }
            "MLB_Base" => ["Blend_Mask_Contrast", "Blend_Mask_Power", "Blend_Mask_Opacity"],
            "MLB_Dirt" => ["Dirt_Mask_Contrast", "Dirt_Mask_Power", "Dirt_Mask_Opacity"],
            other => return Err(format!("Unsupported window layer blend: {other}").into()),
        };
        // OverwriteLayerAsset only decides whether the grime colour binds on the blend or on its layer.
        if let Some((_, name)) = switches.iter().find(|(index, name)| *index == blend && !matches!(*name, "Overlay" | "OverwriteLayerAsset")) {
            return Err(format!("Unsupported window blend switch: {name}").into());
        }
        if let Some((_, _, name)) = bound.numeric.keys().chain(bound.textures.keys())
            .find(|(association, index, name)| *association == "BlendParameter" && *index == blend && !BLEND_INPUTS.contains(name)) {
            return Err(format!("Unsupported window blend input: {name}").into());
        }
        let paint = if function == "MLB_Base" {
            let (color, packed) = (format!("color{layer}"), format!("packed{layer}"));
            textures.insert(color.clone(), bound.texture(layer, "BaseColor Map", true)?.ok_or("Window surface layer binds no base color")?);
            let nnrm = bound.texture(layer, "NNRM Map", false)?;
            let metallic = match (bound.optional("LayerParameter", layer, "Metallic_Value")?, &nnrm) {
                (Some(value), _) => [value; 2],
                (None, Some(_)) => [bound.scalar("LayerParameter", layer, "MetalicMin")?, bound.scalar("LayerParameter", layer, "MetalicMax")?],
                (None, None) => return Err("Unknown window layer metallic inputs".into()),
            };
            let normal = match nnrm { Some(texture) => Some(texture), None => bound.texture(layer, "NNRE Map", false)? };
            textures.insert(packed.clone(), normal.ok_or("Window surface layer binds no packed normal map")?);
            let tint = bound.color("LayerParameter", layer, "BaseTint")?;
            Paint::Surface { color, packed, metallic,
                tint_amount: if tint.is_some() { bound.optional("LayerParameter", layer, "BaseColor_TintAmount")?.unwrap_or(1.0) } else { 0.0 },
                tint: tint.unwrap_or([1.0; 3]),
                multiply: bound.optional("LayerParameter", layer, "BaseColorMultiply")?.unwrap_or(1.0),
                desaturation: bound.optional("LayerParameter", layer, "BaseColorDesaturationAmount")?.unwrap_or(0.0),
                roughness: [bound.scalar("LayerParameter", layer, "RoughnessMin")?, bound.scalar("LayerParameter", layer, "RoughnessMax")?],
                levels: bound.numeric.get(&("LayerParameter", layer, "Roughness_Levels")).map(|v| crate::unreal_masked::vector(v)).transpose()?.unwrap_or([0.0, 0.5, 1.0, 0.5]) }
        } else {
            let color = match bound.color("BlendParameter", blend, "Dirt_Color_A")? { Some(color) => Some(color), None => bound.color("LayerParameter", layer, "FlatColor Value")? };
            let orm = match bound.color("BlendParameter", blend, "Dirt_ORM_A")? { Some(orm) => Some(orm), None => bound.color("LayerParameter", layer, "FlatORM Value")? };
            Paint::Grime { color: color.ok_or("Window grime layer has no color")?, amount: bound.scalar("BlendParameter", blend, "Blend_Amount")?,
                overlay: switches.contains(&(blend, "Overlay")), roughness: orm.map_or(1.0, |orm| orm[1]), metallic: orm.map_or(1.0, |orm| orm[2]) }
        };
        let channel = bound.numeric.get(&("BlendParameter", blend, "Channel")).ok_or("Missing window mask channel")?;
        let channel = crate::unreal_masked::vector(channel)?;
        let selected = channel.iter().position(|c| *c == 1.0).filter(|_| channel.iter().sum::<f32>() == 1.0).ok_or("Window mask channel must be one-hot")?;
        layers.push(Layer { mask: masks.last().ok_or("Window layer blends without a mask")?.clone(), channel: selected, paint,
            contrast: bound.scalar("BlendParameter", blend, prefix[0])?, power: bound.scalar("BlendParameter", blend, prefix[1])?,
            opacity: bound.scalar("BlendParameter", blend, prefix[2])? });
    }
    let streaming: BTreeMap<_, _> = chain.iter().flat_map(|p| p["TextureStreamingData"].as_array().into_iter().flatten())
        .filter_map(|t| Some((t["TextureName"].as_str()?, t["UVChannelIndex"].as_u64()?))).collect();
    // A UV unit covers one tile of a UDIM sheet, while the converted texture is the whole sheet.
    let mut mappings: Vec<_> = masks.iter().map(|key| {
        let uv_set = textures[key]["source"].as_str().and_then(|s| s.rsplit('.').next()).and_then(|name| streaming.get(name)).copied().unwrap_or(1);
        (uv_set, [0, 1].map(|axis| textures[key]["udim_tiles"][axis].as_u64().unwrap_or(1).max(1)))
    }).collect();
    mappings.dedup();
    if mappings.len() > 1 { return Err("Window masks use different UV mappings".into()); }
    let (uv_set, tiles) = mappings.first().copied().unwrap_or((0, [1, 1]));
    textures.insert("dirt".into(), bound.texture(0, "Dirt Map", false)?.ok_or("Missing window dirt map")?);
    let glass = |name| bound.scalar("LayerParameter", 0, name);
    let minimum = glass("Glass_Color_Min")?;
    let window = Window { layers, glass: Glass {
        color: bound.color("LayerParameter", 0, "Glass_Color")?.ok_or("Missing window glass color")?.map(|c| c * minimum),
        roughness: glass("Roughness_Value")?, metallic: glass("Metallic_Value")?,
        dirt_color: bound.color("LayerParameter", 0, "DirtMap_Color")?.ok_or("Missing window dirt color")?.map(|c| c * minimum),
        dirt_roughness: glass("DirtMap_Roughness")?, dirt_range: [glass("DirtMap_Min")?, glass("DirtMap_Max")?], dirt_intensity: glass("DirtMap_Intensity")? } };
    Ok(json!({"schema":"bethesda-unreal-nnrm-v2","source":export["source"],"textures":textures,"window":window,"uv_set":uv_set,"uv":[1.0 / tiles[0] as f64, 1.0 / tiles[1] as f64, 0.0, 0.0],
        "scalars":{"Normal Strength":1.0,"Specular":glass("Specular_Value")?,"RoughnessMin":0.0,"RoughnessMax":1.0},"metallic_range":[0.0,1.0],
        "notes":["Iron, wood and glass dirt use the mean of their textures; their normal maps are dropped",
            "The interior cubemap over the glass and its night glow are not reproduced"],
        "proof":{"recipe":"oblivion-window-v1","resource_hashes":resources.iter().map(|r| &r["resource_hash"]).collect::<Vec<_>>()}}))
}

/// The share of texels with each byte value, for each channel.
fn shares(image: &ScratchImage) -> Result<[[f32; 256]; 4]> {
    let image = top_mip_rgba(image)?;
    let mut counts = [[0u32; 256]; 4];
    for pixel in image.pixels().chunks_exact(4) {
        for (count, &value) in counts.iter_mut().zip(pixel) { count[usize::from(value)] += 1; }
    }
    let texels = (image.pixels().len() / 4) as f64;
    Ok(counts.map(|channel| channel.map(|count| (f64::from(count) / texels) as f32)))
}

fn mean(image: &ScratchImage, srgb: bool) -> Result<[f32; 4]> {
    let shares = shares(image)?;
    Ok(from_fn(|c| (0..=255u8).map(|v| shares[c][usize::from(v)] * if srgb && c < 3 { srgb_to_linear(v) } else { f32::from(v) / 255.0 }).sum()))
}

fn image(width: usize, height: usize, pixels: &[u8]) -> Result<ScratchImage> {
    let mut image = ScratchImage::default();
    image.initialize_2d(DXGI_FORMAT::DXGI_FORMAT_R8G8B8A8_UNORM, width, height, 1, 1, CP_FLAGS::CP_FLAGS_NONE)?;
    if image.pixels().len() != pixels.len() { return Err("Unexpected window texture layout".into()); }
    image.pixels_mut().copy_from_slice(pixels);
    Ok(image)
}

impl Window {
    /// Returns the base colour (sRGB) and the packed normal, roughness and metallic map.
    /// `load` takes a texture key and whether that texture is a colour.
    pub(super) fn bake(&self, load: &dyn Fn(&str, bool) -> Result<ScratchImage>) -> Result<(ScratchImage, ScratchImage)> {
        // shortcut: a layer keeps only its mean colour, as its textures tile in the first UV set; sample them once a material can read both sets.
        let glass = &self.glass;
        let mut pane = ([0.0; 3], glass.roughness, glass.metallic);
        for (value, share) in shares(&load("dirt", false)?)?[0].iter().enumerate() {
            let dirt = mix(glass.dirt_range[0], glass.dirt_range[1], value as f32 / 255.0) * glass.dirt_intensity;
            for (c, color) in pane.0.iter_mut().enumerate() { *color += share * mix(glass.color[c], glass.dirt_color[c] * dirt, dirt); }
            pane.1 += share * glass.dirt_roughness * dirt;
        }
        let mut size = None;
        let mut masks = BTreeMap::new();
        let mut surfaces = Vec::new();
        for layer in &self.layers {
            if !masks.contains_key(layer.mask.as_str()) {
                let mut mask = top_mip_rgba(&load(&layer.mask, false)?)?;
                let own = (mask.metadata().width, mask.metadata().height);
                let wanted = *size.get_or_insert((own.0.min(MAX_SIZE), own.1.min(MAX_SIZE)));
                if own != wanted { mask = mask.image(0, 0, 0).ok_or("Missing window mask")?.resize(wanted.0, wanted.1, TEX_FILTER_FLAGS::TEX_FILTER_FORCE_NON_WIC)?; }
                masks.insert(layer.mask.as_str(), mask);
            }
            surfaces.push(match &layer.paint {
                Paint::Surface { color, packed, tint, tint_amount, multiply, desaturation, roughness, levels, metallic } => {
                    let source = mean(&load(color, true)?, true)?;
                    let tinted: [f32; 3] = from_fn(|c| mix(source[c], overlay(source[c], tint[c]), *tint_amount) * multiply);
                    let gray = tinted[0] * 0.3 + tinted[1] * 0.59 + tinted[2] * 0.11;
                    let packed = mean(&load(packed, false)?, false)?;
                    let [low, middle, high, at] = *levels;
                    let rough = if packed[2] < at { mix(low, middle, packed[2] / at) } else { mix(high, middle, ((1.0 - packed[2]) / (1.0 - at)).min(1.0)) };
                    Some((tinted.map(|c| mix(c, gray, *desaturation)), mix(roughness[0], roughness[1], rough), mix(metallic[0], metallic[1], packed[3])))
                }
                Paint::Grime { .. } => None,
            });
        }
        let (width, height) = size.unwrap_or((4, 4));
        let steps: Vec<_> = self.layers.iter().zip(&surfaces).map(|(layer, surface)| (layer, surface, masks[layer.mask.as_str()].pixels())).collect();
        let mut colors = Vec::with_capacity(width * height * 4);
        let mut packed = Vec::with_capacity(width * height * 4);
        for texel in 0..width * height {
            let (mut color, mut roughness, mut metallic) = pane;
            for &(layer, surface, mask) in &steps {
                let value = f32::from(mask[texel * 4 + layer.channel]) / 255.0;
                let value = ((1.0 + 2.0 * layer.contrast) * value - layer.contrast).clamp(0.0, 1.0);
                let weight = layer.opacity * (layer.power * value).clamp(0.0, 1.0);
                match (surface, &layer.paint) {
                    (Some(surface), _) => {
                        color = from_fn(|c| mix(color[c], surface.0[c], weight));
                        roughness = mix(roughness, surface.1, weight);
                        metallic = mix(metallic, surface.2, weight);
                    }
                    (None, Paint::Grime { color: grime, amount, overlay: over, roughness: rougher, metallic: metal }) => {
                        color = from_fn(|c| {
                            let blended = if *over { overlay(color[c], grime[c]) } else { color[c] * grime[c] };
                            mix(color[c], mix(grime[c], blended, *amount), weight)
                        });
                        roughness *= mix(1.0, *rougher, weight);
                        metallic *= mix(1.0, *metal, weight);
                    }
                    (None, Paint::Surface { .. }) => return Err("Window surface layer was not read".into()),
                }
            }
            let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            colors.extend_from_slice(&[linear_to_srgb(color[0]), linear_to_srgb(color[1]), linear_to_srgb(color[2]), 255]);
            packed.extend_from_slice(&[128, 128, byte(roughness), byte(metallic)]);
        }
        Ok((image(width, height, &colors)?, image(width, height, &packed)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(directory: &std::path::Path) -> Value {
        // BGRA masks: the left half is glass and the right half iron (red); the bottom half is grimy (green).
        let mask: Vec<u8> = (0..64).flat_map(|i| [0, if i / 8 >= 4 { 255 } else { 0 }, if i % 8 >= 4 { 255 } else { 0 }, 255]).collect();
        std::fs::write(directory.join("mask.bin"), mask).unwrap();
        std::fs::write(directory.join("iron.bin"), [100u8, 100, 200, 255].repeat(16)).unwrap();
        std::fs::write(directory.join("packed.bin"), [51u8, 128, 128, 255].repeat(16)).unwrap();
        std::fs::write(directory.join("dirt.bin"), [0u8, 0, 51, 255].repeat(16)).unwrap();
        let color = |c: [f64; 3]| json!({"R":c[0],"G":c[1],"B":c[2],"A":0.0});
        let layer = |i: i64, n: &str, v: Value| json!({"ParameterInfo":{"Association":"LayerParameter","Index":i,"Name":n},"Value":v});
        let blend = |i: i64, n: &str, v: Value| json!({"ParameterInfo":{"Association":"BlendParameter","Index":i,"Name":n},"Value":v});
        let texture = |i: i64, n: &str, file: &str, size: usize, srgb: bool| json!({"ParameterInfo":{"Association":"LayerParameter","Index":i,"Name":n},
            "texture":{"status":"exported","source":format!("/Game/{file}.{file}"),"width":size,"height":size,"mips":1,"format":"PF_B8G8R8A8","srgb":srgb,"file":format!("{file}.bin"),"bytes":size*size*4}});
        let numeric = vec![
            layer(0, "Glass_Color", color([0.4, 1.0, 1.0])), layer(0, "Glass_Color_Min", json!(0.25)), layer(0, "Roughness_Value", json!(0.05)),
            layer(0, "Metallic_Value", json!(0.5)), layer(0, "Specular_Value", json!(0.5)), layer(0, "DirtMap_Color", color([1.0; 3])),
            layer(0, "DirtMap_Roughness", json!(1.0)), layer(0, "DirtMap_Min", json!(0.0)), layer(0, "DirtMap_Max", json!(1.0)), layer(0, "DirtMap_Intensity", json!(1.0)),
            blend(2, "Channel", color([1.0, 0.0, 0.0])), blend(2, "Blend_Mask_Contrast", json!(0.0)), blend(2, "Blend_Mask_Power", json!(1.0)), blend(2, "Blend_Mask_Opacity", json!(1.0)),
            layer(3, "RoughnessMin", json!(0.5)), layer(3, "RoughnessMax", json!(0.8)), layer(3, "MetalicMin", json!(0.0)), layer(3, "MetalicMax", json!(1.0)),
            layer(3, "Roughness_Levels", json!({"R":0.0,"G":0.8,"B":1.0,"A":0.5})),
            blend(3, "Channel", color([0.0, 1.0, 0.0])), blend(3, "Dirt_Mask_Contrast", json!(0.0)), blend(3, "Dirt_Mask_Power", json!(1.0)), blend(3, "Dirt_Mask_Opacity", json!(1.0)),
            blend(3, "Blend_Amount", json!(1.0)), layer(4, "FlatColor Value", color([0.25; 3])), layer(4, "FlatORM Value", color([1.0, 1.25, 0.5])),
        ];
        let mut textures = vec![texture(0, "Dirt Map", "dirt", 4, false), texture(2, "Blendmask", "mask", 8, false),
            texture(3, "BaseColor Map", "iron", 4, true), texture(3, "NNRM Map", "packed", 4, false)];
        textures[1]["texture"]["udim_tiles"] = json!([2, 1]);
        let functions = ["MLB_Window_Parallax", "MLB_AddMask", "MLB_Base", "MLB_Dirt"].map(|name| json!({"ObjectName":format!("MaterialFunctionMaterialLayerBlend'{name}'")}));
        json!({"schema":"bethesda-unreal-export-v1","operation":"material","source":"/Game/MIC_window","payload":{"blend_mode":"BLEND_Opaque",
            "parents":[{"Name":"M_Window_Layered"},{"Name":"M_Layered_Base"}],
            "material":{"Properties":{"TextureStreamingData":[{"TextureName":"mask","UVChannelIndex":1},{"TextureName":"iron","UVChannelIndex":0}],
                "StaticParametersRuntime":{"MaterialLayers":{"Layers":[null],"Blends":functions},"StaticSwitchParameters":[
                    {"Value":true,"ParameterInfo":{"Name":"EmissiveOverlay","Association":"EMaterialParameterAssociation::BlendParameter","Index":0}}]}}},
            "compiled_parameters":[{"resource_hash":"window","numeric_parameters":numeric,"texture_parameters":textures}]}})
    }

    #[test]
    fn a_window_keeps_its_iron_frame_apart_from_its_glass() {
        let root = tempfile::tempdir().unwrap();
        let normalized = crate::unreal::normalize_export(&window(root.path()), "oblivion-auto-v1").unwrap();
        assert_eq!((&normalized["uv_set"], &normalized["uv"]), (&json!(1), &json!([0.5, 1.0, 0.0, 0.0])));
        let output = root.path().join("output");
        crate::unreal::convert_nnrm_manifest(&normalized, root.path(), &output, "window").unwrap();
        let read = |suffix: &str| directxtex_native::read_dds_rgba_image(&output.join(format!("Textures/window_{suffix}.dds"))).unwrap();
        let (color, surface) = (read("d"), read("rmaos"));
        let near = |pixels: &[u8], x: usize, y: usize, expected: [u8; 3]| {
            let at = &pixels[(y * 8 + x) * 4..][..3];
            assert!(at.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 4), "{x},{y}: {at:?} is not {expected:?}");
        };
        near(&color.rgba, 1, 1, [85, 126, 126]);
        near(&color.rgba, 6, 1, [200, 100, 100]);
        near(&color.rgba, 1, 6, [41, 65, 65]);
        near(&color.rgba, 6, 6, [106, 50, 50]);
        near(&surface.rgba, 1, 1, [64, 128, 255]);
        near(&surface.rgba, 6, 1, [152, 255, 255]);
        near(&surface.rgba, 1, 6, [80, 64, 255]);
    }

    #[test]
    fn windows_with_unread_layers_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let mut export = window(root.path());
        export["payload"]["material"]["Properties"]["StaticParametersRuntime"]["MaterialLayers"]["Blends"][2]["ObjectName"] = json!("MaterialFunctionMaterialLayerBlend'MLB_Window_TextureOverlay'");
        assert!(normalize_export(&export).unwrap_err().to_string().contains("MLB_Window_TextureOverlay"));
        let mut export = window(root.path());
        export["payload"]["material"]["Properties"]["StaticParametersRuntime"]["StaticSwitchParameters"] =
            json!([{"Value":true,"ParameterInfo":{"Name":"UseMaskInvert","Association":"EMaterialParameterAssociation::BlendParameter","Index":2}}]);
        assert!(normalize_export(&export).unwrap_err().to_string().contains("UseMaskInvert"));
        let mut export = window(root.path());
        export["payload"]["compiled_parameters"][0]["texture_parameters"].as_array_mut().unwrap()
            .push(json!({"ParameterInfo":{"Association":"BlendParameter","Index":2,"Name":"BreakupMap"},"texture":{"status":"exported"}}));
        assert!(normalize_export(&export).unwrap_err().to_string().contains("BreakupMap"));
    }
}
