use crate::unreal::PBRM_VERSION;
use directxtex_native::DDS_FLAGS;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs,
    path::{Component, Path},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const HASH: &str = "C059E9F4FF13FFAD7C24BFAB11910B1629BC8C18";
const SCHEMA: &str = "bethesda-unreal-layer-stack-v1";

struct Parameters {
    values: BTreeMap<(String, i64, String), Value>,
}
impl Parameters {
    fn take(&mut self, association: &str, index: i64, name: &str) -> Result<Value> {
        self.values
            .remove(&(association.into(), index, name.into()))
            .ok_or_else(|| format!("Missing active parameter {association}:{index}:{name}").into())
    }
    fn scalar(&mut self, a: &str, i: i64, n: &str) -> Result<f64> {
        self.take(a, i, n)?
            .as_f64()
            .filter(|v| v.is_finite())
            .ok_or_else(|| format!("Invalid scalar {a}:{i}:{n}").into())
    }
    fn vector(&mut self, a: &str, i: i64, n: &str) -> Result<[f64; 4]> {
        let v = self.take(a, i, n)?;
        let mut result = [0.; 4];
        for (j, k) in ["R", "G", "B", "A"].iter().enumerate() {
            result[j] = v[k]
                .as_f64()
                .filter(|v| v.is_finite())
                .ok_or("Invalid vector component")?;
        }
        Ok(result)
    }
    fn channel(&mut self, i: i64, n: &str) -> Result<usize> {
        let v = self.vector("BlendParameter", i, n)?;
        let selected = v
            .iter()
            .position(|x| *x == 1.)
            .ok_or("Channel must be one-hot")?;
        if v.iter().enumerate().any(|(j, x)| j != selected && *x != 0.) {
            return Err("Channel must be one-hot".into());
        }
        Ok(selected)
    }
    fn mask(
        &mut self,
        i: i64,
        texture: usize,
        mode: u32,
        dirt: bool,
        invert: bool,
    ) -> Result<Value> {
        let prefix = if dirt { "Dirt" } else { "Blend" };
        Ok(
            json!({"texture":texture,"channel":self.channel(i,"Channel")?,"mode":mode,
            "contrast":self.scalar("BlendParameter",i,&format!("{prefix}_Mask_Contrast"))?,
            "power":self.scalar("BlendParameter",i,&format!("{prefix}_Mask_Power"))?,
            "opacity":self.scalar("BlendParameter",i,&format!("{prefix}_Mask_Opacity"))?,"invert":invert}),
        )
    }
}

struct Textures<'a> {
    bindings: &'a [Value],
    used: Vec<Value>,
    visited: BTreeSet<(String, i64, String)>,
}
impl Textures<'_> {
    fn texture(&mut self, a: &str, i: i64, name: &str, srgb: bool) -> Result<usize> {
        let matches: Vec<_> = self
            .bindings
            .iter()
            .filter(|v| {
                v["ParameterInfo"]["Association"] == a
                    && v["ParameterInfo"]["Index"] == i
                    && v["ParameterInfo"]["Name"] == name
            })
            .collect();
        if matches.len() != 1 {
            return Err(format!("Missing or duplicate texture {a}:{i}:{name}").into());
        }
        self.visited.insert((a.into(), i, name.into()));
        let t = &matches[0]["texture"];
        if t["status"] != "exported" || t["srgb"] != srgb {
            return Err(format!("Unavailable texture or incorrect color space: {name}").into());
        }
        let _: super::unreal::Texture = serde_json::from_value(t.clone())?;
        if let Some(index) = self.used.iter().position(|v| v == t) {
            return Ok(index);
        }
        if self.used.len() == 14 {
            return Err("Layer stack exceeds 14 textures".into());
        }
        self.used.push(t.clone());
        Ok(self.used.len() - 1)
    }
}

pub fn normalize_export(manifest: &Value) -> Result<Value> {
    if manifest["schema"] != "bethesda-unreal-export-v1"
        || manifest["operation"] != "material"
        || manifest["payload"]["blend_mode"] != "BLEND_Opaque"
    {
        return Err("Unsupported layered material export or blend mode".into());
    }
    let resources = manifest["payload"]["compiled_parameters"]
        .as_array()
        .ok_or("Missing effective compiled parameters")?;
    if resources.is_empty() {
        return Err("Missing compiled resources".into());
    }
    let first = &resources[0];
    for r in resources {
        if r["resource_hash"] != HASH
            || r["numeric_parameters"] != first["numeric_parameters"]
            || r["texture_parameters"] != first["texture_parameters"]
        {
            return Err("Unreviewed shader identity or quality-dependent layer parameters".into());
        }
    }
    let mut p = Parameters {
        values: BTreeMap::new(),
    };
    for v in first["numeric_parameters"]
        .as_array()
        .ok_or("Missing numeric bindings")?
    {
        let info = &v["ParameterInfo"];
        let key = (
            info["Association"]
                .as_str()
                .ok_or("Missing association")?
                .into(),
            info["Index"].as_i64().ok_or("Missing parameter index")?,
            info["Name"]
                .as_str()
                .ok_or("Missing parameter name")?
                .into(),
        );
        if p.values.insert(key, v["Value"].clone()).is_some() {
            return Err("Duplicate numeric binding".into());
        }
    }
    let mut t = Textures {
        bindings: first["texture_parameters"]
            .as_array()
            .ok_or("Missing texture bindings")?,
        used: vec![],
        visited: BTreeSet::new(),
    };
    let bm = t.texture("LayerParameter", 1, "Blendmask", false)?;
    let dm = t.texture("LayerParameter", 7, "Blendmask", false)?;
    let mut surfaces = vec![];
    for (index, blend) in [(0, 0), (2, 1), (3, 2), (4, 3), (5, 4), (13, 12)] {
        let albedo = t.texture("LayerParameter", index, "BaseColor Map", true)?;
        let nnre = t.texture("LayerParameter", index, "NNRE Map", false)?;
        let mut detail = -1i32;
        let mut detail_values = [1., 0.];
        if index == 0 || index == 4 {
            detail = t.texture("LayerParameter", index, "Base Normal Map", false)? as i32;
            let uv = p.vector("LayerParameter", index, "BaseNormal_UVParameters")?;
            if uv[0] != uv[1] || uv[2] != 0. || uv[3] != 0. {
                return Err("Unsupported detail normal UV transform".into());
            }
            detail_values = [
                uv[0],
                p.scalar("LayerParameter", index, "BaseNormal Strength")?,
            ];
        }
        let tint = if [0, 2, 3, 5].contains(&index) {
            let c = p.vector("LayerParameter", index, "BaseTint")?;
            [
                c[0],
                c[1],
                c[2],
                p.scalar("LayerParameter", index, "BaseColor_TintAmount")?,
            ]
        } else {
            [0.; 4]
        };
        if p.vector("LayerParameter", index, "Roughness_Levels")? != [0., 0.5, 1., 0.5]
            || p.scalar("LayerParameter", index, "Metallic_Value")? != 0.
            || p.scalar("LayerParameter", index, "MetalicMin")? != 0.
            || p.scalar("LayerParameter", index, "MetalicMax")? != 1.
            || p.scalar("LayerParameter", index, "Specular")? != 0.5
        {
            return Err("Unsupported roughness levels, metallic, or specular".into());
        }
        let mask = if index == 0 {
            json!({"texture":bm,"channel":0,"mode":0,"contrast":0.,"power":1.,"opacity":1.,"invert":false})
        } else {
            p.mask(
                blend,
                if index == 13 { dm } else { bm },
                if index == 13 { 2 } else { 0 },
                false,
                index == 13,
            )?
        };
        surfaces.push(json!({"albedo":albedo,"nnre":nnre,"detail":detail,"detailScaleStrength":detail_values,
            "uv":p.vector("LayerParameter",index,"UVParameters")?,"rotation":p.scalar("LayerParameter",index,"UVParameters_Rotation")?,
            "tint":tint,"multiply":p.scalar("LayerParameter",index,"BaseColorMultiply")?,
            "desaturation":p.scalar("LayerParameter",index,"BaseColorDesaturationAmount")?,
            "normalStrength":p.scalar("LayerParameter",index,"Normal Strength")?,
            "roughness":[p.scalar("LayerParameter",index,"RoughnessMin")?,p.scalar("LayerParameter",index,"RoughnessMax")?],"mask":mask}));
    }
    if surfaces[0]["detail"] != surfaces[3]["detail"] {
        return Err("Distinct detail normal textures are unsupported".into());
    }
    let mut modifiers = vec![];
    for i in 7..=10 {
        let c = p.vector("LayerParameter", i + 1, "FlatColor Value")?;
        let orm = p.vector("LayerParameter", i + 1, "FlatORM Value")?;
        if orm[0] != 1. || orm[2] != 1. || p.scalar("BlendParameter", i, "Emissive_Blending")? != 1.
        {
            return Err("Unsupported modifier AO, metallic or emissive".into());
        }
        modifiers.push(json!({"color":[c[0],c[1],c[2],p.scalar("BlendParameter",i,"Blend_Amount")?],"roughnessMultiplier":orm[1],"operation":if i==10 {1}else{0},"mask":p.mask(i,dm,if i==8 {1}else{0},true,false)?}));
    }
    let breakup_texture = t.texture("BlendParameter", 12, "BreakupMap", false)?;
    if t.texture("BlendParameter", 8, "BreakupMap", false)? != breakup_texture {
        return Err("Distinct breakup textures are unsupported".into());
    }
    let channel = p.channel(12, "BreakupMapChannel")?;
    if p.channel(8, "BreakupMapChannel")? != channel {
        return Err("Distinct breakup channels are unsupported".into());
    }
    let tiling = p.scalar("BlendParameter", 12, "Breakup_WA_Tiling")?;
    if tiling <= 0. {
        return Err("Nonpositive world breakup tiling".into());
    }
    let offset = p.vector("BlendParameter", 12, "Breakup_WA_Offset")?;
    if offset[2] != 0. || offset[3] != 0. {
        return Err("Unsupported world offset components".into());
    }
    let breakup = json!({"texture":breakup_texture,"channel":channel,"worldScale":-1./tiling.abs(),"worldOffset":[offset[0],offset[1]],
        "worldRotation":p.scalar("BlendParameter",12,"Breakup_WA_Rotation")?,"transitionContrast":p.scalar("BlendParameter",12,"Breakup_WA_TransitionContrast")?,
        "uv":p.vector("BlendParameter",8,"Breakup_UVParameters")?,"uvRotation":p.scalar("BlendParameter",8,"Breakup_UVParameters_Rotation")?,
        "world":[p.scalar("BlendParameter",12,"Breakup_Mask_Min")?,p.scalar("BlendParameter",12,"Breakup_Mask_Contrast")?,p.scalar("BlendParameter",12,"Breakup_Mask_Power")?],
        "dirt":[p.scalar("BlendParameter",8,"Breakup_Mask_Min")?,p.scalar("BlendParameter",8,"Breakup_Mask_Contrast")?,p.scalar("BlendParameter",8,"Breakup_Mask_Power")?]});
    if p.vector("GlobalParameter", -1, "SelectionColor")? != [0.; 4]
        || p.scalar("GlobalParameter", -1, "SpecularRain")? as f32 != 0.1f32
        || !p.values.is_empty()
    {
        return Err("Unsupported active numeric binding".into());
    }
    for binding in t.bindings {
        let i = &binding["ParameterInfo"];
        let key = (
            i["Association"]
                .as_str()
                .ok_or("Missing texture association")?
                .to_owned(),
            i["Index"].as_i64().ok_or("Missing texture index")?,
            i["Name"].as_str().ok_or("Missing texture name")?.to_owned(),
        );
        if !t.visited.contains(&key) && key != ("GlobalParameter".into(), -1, "None".into()) {
            return Err("Unknown active texture binding".into());
        }
    }
    Ok(
        json!({"schema":SCHEMA,"sourceExport":manifest,"source":manifest["source"],"proof":{"resourceHash":HASH,"pixelShader":"20DD3A9143614E1939BAD5355D5AF0E332DB0B15","weather":"dry"},"textures":t.used,
        "unrealLayers":{"semantics":"ue5-layer-stack-dry-v1","sourceWorld":[[1.42875,0.,0.,0.],[0.,-1.42875,0.,0.],[0.,0.,1.42875,0.]],"surfaces":surfaces,"modifiers":modifiers,"breakup":breakup}}),
    )
}

pub fn reviewed(export: &Value) -> bool {
    export["payload"]["compiled_parameters"].as_array()
        .is_some_and(|resources| !resources.is_empty() && resources.iter().all(|r| r["resource_hash"] == HASH))
}

/// Only the base layer is kept, and the layers over it mostly darken it. With all its layers none of the nine brightest
/// materials averages more than this, while one base alone is brighter than white.
const BASE_LAYER_MAXIMUM_LUMINANCE: f64 = 0.62;

/// Flattens an unreviewed layer stack to its base layer (index 0), the surface every other layer blends over.
/// Dirt, edge-wear and overlay layers are dropped; the base layer's tint, desaturation and multiply are baked.
pub fn normalize_dominant_layer(export: &Value) -> Result<Value> {
    let payload = &export["payload"];
    if export["schema"] != "bethesda-unreal-export-v1" || export["operation"] != "material" {
        return Err("Expected a Bethesda Unreal material export".into());
    }
    if payload["blend_mode"] != "BLEND_Opaque" {
        return Err("Layered material blend mode needs another recipe".into());
    }
    if crate::unreal_windows::handles(payload) {
        return crate::unreal_windows::normalize_export(export);
    }
    let resources = payload["compiled_parameters"].as_array().filter(|r| !r.is_empty()).ok_or("Missing effective compiled parameters")?;
    let mut common = None;
    let mut dropped = BTreeSet::new();
    for resource in resources {
        let mut numeric = BTreeMap::new();
        for v in resource["numeric_parameters"].as_array().ok_or("Missing numeric bindings")? {
            let info = &v["ParameterInfo"];
            if info["Association"] == "LayerParameter" && info["Index"] == 0 {
                numeric.insert(info["Name"].as_str().ok_or("Missing parameter name")?.to_owned(), v["Value"].clone());
            }
        }
        let mut textures = BTreeMap::new();
        for v in resource["texture_parameters"].as_array().ok_or("Missing texture bindings")? {
            let info = &v["ParameterInfo"];
            match (info["Association"].as_str(), info["Index"].as_i64()) {
                (Some("LayerParameter"), Some(0)) => { textures.insert(info["Name"].as_str().ok_or("Missing texture name")?.to_owned(), v["texture"].clone()); }
                (Some("LayerParameter" | "BlendParameter"), Some(index)) => { dropped.insert(index); }
                _ => {}
            }
        }
        let layer = json!({"numeric":numeric,"textures":textures});
        if common.as_ref().is_some_and(|c| c != &layer) {
            return Err("Quality levels disagree on the base layer".into());
        }
        common = Some(layer);
    }
    let layer = common.ok_or("Missing compiled resources")?;
    let mut textures = serde_json::Map::new();
    let mut packed = None;
    for (name, texture) in layer["textures"].as_object().into_iter().flatten() {
        let (key, srgb) = match name.as_str() {
            "BaseColor Map" => ("base_color", true),
            "NNRE Map" | "NNRM Map" => ("nnrm", false),
            "Base Normal Map" => continue,
            _ => return Err(format!("Base layer is not a BaseColor/NNRE surface: {name}").into()),
        };
        if key == "nnrm" { packed = Some(name.as_str()); }
        if texture["status"] != "exported" || texture["srgb"] != srgb {
            return Err(format!("Unavailable texture or incorrect color space: {name}").into());
        }
        let _: super::unreal::Texture = serde_json::from_value(texture.clone())?;
        if textures.insert(key.into(), texture.clone()).is_some() {
            return Err("Base layer binds two packed normal maps".into());
        }
    }
    if textures.len() != 2 {
        return Err("Base layer is not a BaseColor/NNRE surface".into());
    }
    let mut numeric = layer["numeric"].as_object().cloned().unwrap_or_default();
    if numeric.keys().any(|name| name.starts_with("WA_")) {
        return Err("World-aligned base layer (WA_*) needs world-space UVs".into());
    }
    let mut take = |name: &str| numeric.remove(name);
    let scalar = |value: Option<Value>, name: &str| -> Result<Option<f64>> {
        value.map(|v| v.as_f64().filter(|v| v.is_finite()).ok_or_else(|| format!("Invalid base-layer scalar {name}").into())).transpose()
    };
    let uv = take("UVParameters").map_or(Ok([1., 1., 0., 0.]), |v| crate::unreal_masked::vector(&v))?;
    if uv[0] == 0. || uv[1] == 0. {
        return Err("Degenerate base-layer UV scale".into());
    }
    if scalar(take("UVParameters_Rotation"), "UVParameters_Rotation")?.is_some_and(|r| r != 0.) {
        return Err("Rotated base-layer UVs need another recipe".into());
    }
    if take("Roughness_Levels").map(|v| crate::unreal_masked::vector(&v)).transpose()?.is_some_and(|levels| levels != [0., 0.5, 1., 0.5]) {
        return Err("Non-identity base-layer Roughness_Levels remap".into());
    }
    let mut scalars = serde_json::Map::new();
    for (name, range) in [("Normal Strength", Some(8.)), ("Specular", Some(1.)), ("RoughnessMin", None), ("RoughnessMax", None)] {
        let value = scalar(take(name), name)?.ok_or_else(|| format!("Missing base-layer parameter: {name}"))?;
        if range.is_some_and(|max| !(0. ..=max).contains(&value)) {
            return Err(format!("Base-layer scalar out of range: {name} {value}").into());
        }
        scalars.insert(name.into(), json!(value));
    }
    let tint = take("BaseTint").map(|v| crate::unreal_masked::vector(&v)).transpose()?;
    let amount = scalar(take("BaseColor_TintAmount"), "BaseColor_TintAmount")?.unwrap_or(1.);
    let multiply = scalar(take("BaseColorMultiply"), "BaseColorMultiply")?.unwrap_or(1.).max(0.);
    let desaturation = scalar(take("BaseColorDesaturationAmount"), "BaseColorDesaturationAmount")?.unwrap_or(0.);
    let metallic_value = scalar(take("Metallic_Value"), "Metallic_Value")?;
    let metallic_range = [scalar(take("MetalicMin"), "MetalicMin")?, scalar(take("MetalicMax"), "MetalicMax")?];
    let detail = [take("BaseNormal Strength"), take("BaseNormal_UVParameters")];
    // A black EmissiveColor makes the base layer's emissive range and power inert.
    let emissive = take("EmissiveColor").map(|v| crate::unreal_masked::vector(&v)).transpose()?;
    if emissive.is_some_and(|color| color[..3] != [0.; 3]) {
        return Err("Emissive base layer needs another recipe".into());
    }
    if emissive.is_some() {
        for name in ["Emissive Min", "Emissive Max", "Emissive_Power"] { take(name); }
    }
    if let Some(name) = numeric.keys().next() {
        return Err(format!("Unsupported base-layer parameter: {name}").into());
    }
    // Metallic_Value is the constant the base layer compiles to; only an NNRM alpha can carry a metallic range.
    let metallic = match (metallic_value, metallic_range, packed) {
        (Some(value), _, _) => [value, value],
        (None, [Some(min), Some(max)], Some("NNRM Map")) => [min, max],
        _ => return Err("Unknown base-layer metallic inputs".into()),
    };
    if metallic.iter().any(|v| !(0. ..=1.).contains(v)) {
        return Err("Base-layer metallic out of range".into());
    }
    dropped.remove(&0);
    let mut notes = vec![format!("Flattened to base layer 0; {} blended layer/mask slot(s) {:?} are dropped", dropped.len(), dropped),
        "Base-layer BaseTint is baked as an overlay by BaseColor_TintAmount, then BaseColorMultiply, then UE Desaturation".to_string()];
    if detail.iter().any(Option::is_some) || layer["textures"]["Base Normal Map"].is_object() {
        notes.push("Base-layer detail normal map is dropped".into());
    }
    Ok(json!({"schema":"bethesda-unreal-nnrm-v2","source":export["source"],"textures":textures,"scalars":scalars,
        "metallic_range":metallic,"uv":uv,"two_sided":false,
        "base_color_adjust":{"desaturation":desaturation,"multiply":[multiply, multiply, multiply],"maximum_luminance":BASE_LAYER_MAXIMUM_LUMINANCE,
            "overlay_tint":tint.map(|[r, g, b, _]| [f64::from(r), f64::from(g), f64::from(b), amount])},
        "notes":notes,"proof":{"recipe":"oblivion-layer-dominant-v1","resource_hashes":resources.iter().map(|r| &r["resource_hash"]).collect::<Vec<_>>()}}))
}

pub fn convert(normalized: &Value, input: &Path, output: &Path, prefix: &str) -> Result<()> {
    if normalized["schema"] != SCHEMA
        || prefix.is_empty()
        || prefix.contains(['\\', ':'])
        || Path::new(prefix)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err("Invalid layered material or output prefix".into());
    }
    if normalize_export(&normalized["sourceExport"])? != *normalized {
        return Err("Layer recipe differs from verified source export".into());
    }
    let textures = normalized["textures"]
        .as_array()
        .ok_or("Missing layer textures")?;
    let mut loaded = vec![];
    for t in textures {
        let texture = serde_json::from_value(t.clone())?;
        loaded.push(super::unreal::load_texture(
            input,
            &texture,
            if t["srgb"] == true {
                "base_color"
            } else {
                "linear"
            },
        )?);
    }
    let mut document = json!({"schema":"FO4.PBRM.Material","schemaVersion":PBRM_VERSION,"shader":"Standard",
        "secondaryUvEnabled":true,"requirements":{"standard.unrealLayerStack":1},
        "settings":{"Transparency/Composition":{"mode":"Opaque","alpha":1.},"Shading/Core":{"twoSided":false}},"unrealLayers":normalized["unrealLayers"],"sourceProof":normalized["proof"]});
    document["unrealLayers"]["textures"] = Value::Array(
        textures
            .iter()
            .enumerate()
            .map(|(i, t)| json!({"path":format!("{prefix}_layer{i}.dds"),"srgb":t["srgb"]}))
            .collect(),
    );
    fs::create_dir(output)?;
    fs::create_dir_all(
        output
            .join(format!("Textures/{prefix}"))
            .parent()
            .ok_or("Invalid texture directory")?,
    )?;
    fs::create_dir_all(
        output
            .join(format!("Materials/{prefix}"))
            .parent()
            .ok_or("Invalid material directory")?,
    )?;
    for (i, image) in loaded.iter().enumerate() {
        fs::write(
            output.join(format!("Textures/{prefix}_layer{i}.dds")),
            image.save_dds(DDS_FLAGS::DDS_FLAGS_NONE)?.buffer(),
        )?;
    }
    let base = normalized["unrealLayers"]["surfaces"][0]["albedo"]
        .as_u64()
        .ok_or("Missing fallback albedo")? as usize;
    let normal = normalized["unrealLayers"]["surfaces"][0]["nnre"]
        .as_u64()
        .ok_or("Missing fallback normal")? as usize;
    let mut fallback = super::unreal::material(prefix);
    fallback.DiffuseTexture = format!("{prefix}_layer{base}.dds");
    fallback.NormalTexture = format!("{prefix}_layer{normal}.dds");
    fs::write(
        output.join(format!("Materials/{prefix}.bgsm")),
        crate::bgsm::write(&fallback),
    )?;
    let payload = serde_json::to_vec_pretty(&document)?;
    let mut envelope = b"PBRM".to_vec();
    envelope.extend_from_slice(&PBRM_VERSION.to_le_bytes());
    envelope.extend_from_slice(&u32::try_from(payload.len())?.to_le_bytes());
    envelope.extend_from_slice(&payload);
    fs::write(output.join(format!("Materials/{prefix}.pbrm")), envelope)?;
    fs::write(
        output.join("material.pbrm.json"),
        serde_json::to_vec_pretty(&document)?,
    )?;
    fs::write(
        output.join("conversion.json"),
        serde_json::to_vec_pretty(
            &json!({"schema":SCHEMA,"source":normalized["source"],"proof":normalized["proof"],"material":format!("Materials/{prefix}.pbrm"),"texture_count":textures.len(),"flattened":false}),
        )?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn synthetic() -> Value {
        let mut numeric = vec![];
        let mut add = |a: &str, i: i64, n: &str, v: Value| {
            numeric.push(json!({"ParameterInfo":{"Association":a,"Index":i,"Name":n},"Value":v}))
        };
        let vector = |v: [f64; 4]| json!({"R":v[0],"G":v[1],"B":v[2],"A":v[3]});
        for i in [0, 2, 3, 4, 5, 13] {
            for (n, v) in [
                ("Normal Strength", 1.),
                ("UVParameters_Rotation", 0.),
                ("BaseColorMultiply", 0.6),
                ("BaseColorDesaturationAmount", -0.35),
                ("RoughnessMin", 0.),
                ("RoughnessMax", 1.),
                ("Metallic_Value", 0.),
                ("MetalicMin", 0.),
                ("MetalicMax", 1.),
                ("Specular", 0.5),
            ] {
                add("LayerParameter", i, n, json!(v));
            }
            add(
                "LayerParameter",
                i,
                "UVParameters",
                vector([1., 1., 0., 0.]),
            );
            add(
                "LayerParameter",
                i,
                "Roughness_Levels",
                vector([0., 0.5, 1., 0.5]),
            );
            if [0, 2, 3, 5].contains(&i) {
                add("LayerParameter", i, "BaseTint", vector([0.3, 0.4, 0.5, 1.]));
                add("LayerParameter", i, "BaseColor_TintAmount", json!(1.5));
            }
            if i == 0 || i == 4 {
                add(
                    "LayerParameter",
                    i,
                    "BaseNormal_UVParameters",
                    vector([2., 2., 0., 0.]),
                );
                add("LayerParameter", i, "BaseNormal Strength", json!(0.5));
            }
        }
        for i in [1, 2, 3, 4, 7, 8, 9, 10, 12] {
            let prefix = if (7..=10).contains(&i) {
                "Dirt"
            } else {
                "Blend"
            };
            for (suffix, v) in [("Contrast", 0.), ("Power", 1.), ("Opacity", 1.)] {
                add(
                    "BlendParameter",
                    i,
                    &format!("{prefix}_Mask_{suffix}"),
                    json!(v),
                );
            }
            add("BlendParameter", i, "Channel", vector([1., 0., 0., 0.]));
            if (7..=10).contains(&i) {
                add("BlendParameter", i, "Emissive_Blending", json!(1.));
                add("BlendParameter", i, "Blend_Amount", json!(1.2));
                add(
                    "LayerParameter",
                    i + 1,
                    "FlatColor Value",
                    vector([0.3, 0.4, 0.5, 1.]),
                );
                add(
                    "LayerParameter",
                    i + 1,
                    "FlatORM Value",
                    vector([1., 1.2, 1., 0.]),
                );
            }
        }
        for i in [8, 12] {
            for (n, v) in [
                ("Breakup_Mask_Min", 0.),
                ("Breakup_Mask_Contrast", 0.),
                ("Breakup_Mask_Power", 3.5),
            ] {
                add("BlendParameter", i, n, json!(v));
            }
            add(
                "BlendParameter",
                i,
                "BreakupMapChannel",
                vector([0., 1., 0., 0.]),
            );
        }
        for (n, v) in [
            ("Breakup_WA_Tiling", 2500.),
            ("Breakup_WA_Rotation", 0.),
            ("Breakup_WA_TransitionContrast", 0.),
        ] {
            add("BlendParameter", 12, n, json!(v));
        }
        add("BlendParameter", 12, "Breakup_WA_Offset", vector([0.; 4]));
        add(
            "BlendParameter",
            8,
            "Breakup_UVParameters",
            vector([1., 1., 0., 0.]),
        );
        add(
            "BlendParameter",
            8,
            "Breakup_UVParameters_Rotation",
            json!(0.),
        );
        add("GlobalParameter", -1, "SelectionColor", vector([0.; 4]));
        add("GlobalParameter", -1, "SpecularRain", json!(0.1));
        let mut textures = vec![];
        let mut texture = |a: &str, i: i64, n: &str, srgb: bool| {
            textures.push(json!({"ParameterInfo":{"Association":a,"Index":i,"Name":n},"texture":{"status":"exported","width":4,"height":4,"mips":1,"format":"PF_DXT1","srgb":srgb,"file":if srgb{"color.bin"}else{"linear.bin"},"bytes":8}}))
        };
        for i in [0, 2, 3, 4, 5, 13] {
            texture("LayerParameter", i, "BaseColor Map", true);
            texture("LayerParameter", i, "NNRE Map", false);
            if i == 0 || i == 4 {
                texture("LayerParameter", i, "Base Normal Map", false);
            }
        }
        texture("LayerParameter", 1, "Blendmask", false);
        texture("LayerParameter", 7, "Blendmask", false);
        texture("BlendParameter", 8, "BreakupMap", false);
        texture("BlendParameter", 12, "BreakupMap", false);
        json!({"schema":"bethesda-unreal-export-v1","operation":"material","source":"/Game/Synthetic","payload":{"blend_mode":"BLEND_Opaque","compiled_parameters":[{"resource_hash":HASH,"numeric_parameters":numeric,"texture_parameters":textures}]}})
    }
    #[test]
    fn layer_stack_conversion_writes_native_envelope_without_baking() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("color.bin"), [0u8; 8]).unwrap();
        fs::write(directory.path().join("linear.bin"), [0u8; 8]).unwrap();
        let normalized = normalize_export(&synthetic()).unwrap();
        let output = directory.path().join("output");
        convert(&normalized, directory.path(), &output, "test/material").unwrap();
        let envelope = source_vfs::read(output.join("Materials/test/material.pbrm")).unwrap();
        assert_eq!(&envelope[..4], b"PBRM");
        assert_eq!(u32::from_le_bytes(envelope[4..8].try_into().unwrap()), PBRM_VERSION);
        assert_eq!(
            u32::from_le_bytes(envelope[8..12].try_into().unwrap()) as usize,
            envelope.len() - 12
        );
        let document: Value = serde_json::from_slice(&envelope[12..]).unwrap();
        assert_eq!(
            document["unrealLayers"]["surfaces"][0]["desaturation"],
            -0.35
        );
        let dds = source_vfs::read(output.join("Textures/test/material_layer0.dds")).unwrap();
        assert_eq!(&dds[..4], b"DDS ");
        assert_eq!(&dds[dds.len() - 8..], &[0u8; 8]);
        let mut changed = normalized;
        changed["unrealLayers"]["surfaces"][0]["multiply"] = json!(99);
        assert!(
            convert(
                &changed,
                directory.path(),
                &directory.path().join("tampered"),
                "test"
            )
            .is_err()
        );
        assert!(!directory.path().join("tampered").exists());
    }
    #[test]
    fn layer_stack_rejects_unreviewed_active_values() {
        let mut v = synthetic();
        v["payload"]["compiled_parameters"][0]["resource_hash"] = json!("unknown");
        assert!(normalize_export(&v).is_err());
        let mut v = synthetic();
        v["payload"]["compiled_parameters"][0]["numeric_parameters"][7]["Value"] = json!(0.25);
        assert!(normalize_export(&v).is_err());
        let mut v = synthetic();
        v["payload"]["compiled_parameters"][0]["numeric_parameters"].as_array_mut().unwrap().push(json!({"ParameterInfo":{"Association":"LayerParameter","Index":0,"Name":"Unknown"},"Value":0}));
        assert!(normalize_export(&v).is_err());
    }
    fn unreviewed_stack() -> Value {
        let vector = |v: [f64; 4]| json!({"R":v[0],"G":v[1],"B":v[2],"A":v[3]});
        let numeric: Vec<_> = [
            ("UVParameters", vector([4., 4., 0., 0.])), ("UVParameters_Rotation", json!(0.)), ("Normal Strength", json!(1.5)),
            ("BaseTint", vector([0.5, 0.25, 1., 1.])), ("BaseColor_TintAmount", json!(2.)), ("BaseColorMultiply", json!(0.5)),
            ("BaseColorDesaturationAmount", json!(0.3)), ("RoughnessMin", json!(-2.3)), ("RoughnessMax", json!(1.1)),
            ("Roughness_Levels", vector([0., 0.5, 1., 0.5])), ("Metallic_Value", json!(0.)), ("MetalicMin", json!(0.)),
            ("MetalicMax", json!(1.)), ("Specular", json!(0.5)),
        ].into_iter().map(|(n, v)| json!({"ParameterInfo":{"Association":"LayerParameter","Index":0,"Name":n},"Value":v}))
            .chain([json!({"ParameterInfo":{"Association":"LayerParameter","Index":2,"Name":"RoughnessMin"},"Value":0.4})]).collect();
        let texture = |a: &str, i: i64, n: &str, srgb: bool| json!({"ParameterInfo":{"Association":a,"Index":i,"Name":n},
            "texture":{"status":"exported","width":4,"height":4,"mips":1,"format":"PF_DXT1","srgb":srgb,"file":"t.bin","bytes":8}});
        let textures = vec![texture("LayerParameter", 0, "BaseColor Map", true), texture("LayerParameter", 0, "NNRE Map", false),
            texture("LayerParameter", 2, "BaseColor Map", true), texture("LayerParameter", 1, "Blendmask", false), texture("BlendParameter", 8, "BreakupMap", false)];
        let resources: Vec<_> = ["Low", "Num"].iter().map(|q| json!({"shader_map_id":{"QualityLevel":q},"resource_hash":format!("{q}-unreviewed"),
            "numeric_parameters":numeric,"texture_parameters":textures})).collect();
        json!({"schema":"bethesda-unreal-export-v1","operation":"material","source":"/Game/Wall",
            "payload":{"blend_mode":"BLEND_Opaque","parents":[{"Name":"M_Layered_Base"}],"compiled_parameters":resources}})
    }
    #[test]
    fn unreviewed_stack_flattens_to_base_layer_with_baked_color() {
        let mut export = unreviewed_stack();
        assert!(!reviewed(&export));
        let v = crate::unreal::normalize_export(&export, "oblivion-auto-v1").unwrap();
        assert_eq!(v["schema"], "bethesda-unreal-nnrm-v2");
        assert_eq!(v["base_color_adjust"]["multiply"], json!([0.5, 0.5, 0.5]));
        assert_eq!(v["base_color_adjust"]["overlay_tint"], json!([0.5, 0.25, 1.0, 2.0]));
        assert_eq!(v["base_color_adjust"]["desaturation"], 0.3);
        assert_eq!(v["metallic_range"], json!([0.0, 0.0]));
        assert_eq!(v["scalars"]["RoughnessMin"], -2.3);
        assert_eq!(v["uv"], json!([4.0, 4.0, 0.0, 0.0]));
        assert!(v["notes"][0].as_str().unwrap().contains("{1, 2, 8}"));
        assert!(crate::unreal::normalize_export(&export, "oblivion-layer-stack-v1").is_err());
        export["payload"]["compiled_parameters"][1]["numeric_parameters"][2]["Value"] = json!(2.0);
        assert!(normalize_dominant_layer(&export).unwrap_err().to_string().contains("disagree"));
    }
    #[test]
    fn unreviewed_stack_rejects_unexpressible_base_layers() {
        let mut export = unreviewed_stack();
        for r in export["payload"]["compiled_parameters"].as_array_mut().unwrap() {
            r["numeric_parameters"][9]["Value"] = json!({"R":0.0,"G":0.4,"B":1.0,"A":0.5});
        }
        assert!(normalize_dominant_layer(&export).unwrap_err().to_string().contains("Roughness_Levels"));
        let mut export = unreviewed_stack();
        for r in export["payload"]["compiled_parameters"].as_array_mut().unwrap() {
            r["texture_parameters"][0]["ParameterInfo"]["Name"] = json!("Dirt Map");
        }
        assert!(normalize_dominant_layer(&export).unwrap_err().to_string().contains("Dirt Map"));
        let mut export = unreviewed_stack();
        for r in export["payload"]["compiled_parameters"].as_array_mut().unwrap() {
            r["numeric_parameters"].as_array_mut().unwrap().push(json!({"ParameterInfo":{"Association":"LayerParameter","Index":0,"Name":"Glass_Color"},"Value":0}));
        }
        assert!(normalize_dominant_layer(&export).unwrap_err().to_string().contains("Glass_Color"));
        let push = |export: &mut Value, name: &str, value: Value| for r in export["payload"]["compiled_parameters"].as_array_mut().unwrap() {
            r["numeric_parameters"].as_array_mut().unwrap().push(json!({"ParameterInfo":{"Association":"LayerParameter","Index":0,"Name":name},"Value":value}));
        };
        let mut export = unreviewed_stack();
        push(&mut export, "WA_Tiling", json!(100.));
        assert!(normalize_dominant_layer(&export).unwrap_err().to_string().contains("World-aligned"));
        let mut export = unreviewed_stack();
        push(&mut export, "Emissive_Power", json!(1.));
        push(&mut export, "EmissiveColor", json!({"R":0.0,"G":0.0,"B":0.0,"A":1.0}));
        assert!(normalize_dominant_layer(&export).is_ok());
        let mut export = unreviewed_stack();
        push(&mut export, "EmissiveColor", json!({"R":1.0,"G":0.0,"B":0.0,"A":1.0}));
        assert!(normalize_dominant_layer(&export).unwrap_err().to_string().contains("Emissive"));
    }
}
