//! Base-surface readings of Oblivion's special shaders (gems, ghosts, eyes, character cloth, Nanite and SpeedTree
//! foliage). The FO4 PBRM keeps their base colour, normal, roughness and alpha test; the notes list the effects it cannot
//! reproduce.
use serde_json::{Value, json};
use std::collections::BTreeMap;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Shader {
    parent: &'static str,
    blends: &'static [&'static str],
    base: &'static str,
    packed: Option<&'static str>,
    normal: &'static str,
    roughness: &'static [&'static str],
    specular: &'static str,
    /// A base-colour multiply and the switch that enables it (None: always on).
    tint: Option<(&'static str, Option<&'static str>)>,
    /// The foliage shaders' saturation, brightness and contrast vector; they also scale roughness by `RoughnessMultiplier`.
    grade: Option<&'static str>,
    /// Compiled inputs this reading only accepts at their neutral value.
    neutral: &'static [(&'static str, f64)],
    note: &'static str,
}

/// Mean linear luminance below which graded foliage is brightened: the remaster paints many leaves almost black and
/// lights them through their subsurface colour.
const FOLIAGE_MINIMUM_LUMINANCE: f64 = 0.03;

const OPAQUE: &[&str] = &["BLEND_Opaque"];
const SHADERS: [Shader; 7] = [
    Shader { parent: "M_Prop_Crystal", blends: OPAQUE, base: "BaseColor Map", packed: Some("NNR Map"), normal: "Normal Strength",
        roughness: &["RoughnessMin", "RoughnessMax"], specular: "Specular", tint: Some(("BC_ColorTint", Some("Use_BCTint"))), grade: None, neutral: &[],
        note: "Gem refraction, inner normals, parallax, subsurface and emissive layers are not reproduced: the gem is an opaque dielectric" },
    Shader { parent: "M_Ghost", blends: &["BLEND_Translucent"], base: "DiffuseMap", packed: Some("NNR Map"), normal: "Normal Strength",
        roughness: &[], specular: "Specular", tint: None, grade: None, neutral: &[],
        note: "Ghost translucency, refraction and emissive glow are not reproduced: the surface is opaque" },
    Shader { parent: "M_Char_Eye", blends: &["BLEND_Masked", "BLEND_Opaque"], base: "ScleraBaseColor", packed: None, normal: "Normal Strength",
        roughness: &["ScleraRoughness", "ScleraRoughness"], specular: "ScleraSpecularity", tint: None, grade: None, neutral: &[],
        note: "Eye refraction and the procedural iris are not reproduced: the sclera colour covers the eye" },
    Shader { parent: "M_Char_Base", blends: &["BLEND_Masked", "BLEND_Opaque"], base: "BaseColor Map", packed: Some("NNR Map"), normal: "Normal Strength",
        roughness: &["RoughnessMin", "RoughnessMax"], specular: "Specular", tint: None, grade: None,
        neutral: &[("BaseColorMultiply", 1.0), ("BaseColorDesaturationAmount", 0.0), ("OpacityMin", 0.0), ("OpacityMax", 1.0)],
        note: "Fuzzy shading and the PBR Fix Value are not reproduced: the surface is standard PBR" },
    Shader { parent: "M_Foliage_Nanite", blends: &["BLEND_Opaque", "BLEND_Masked"], base: "ALBEDO", packed: Some("NNRT MASK"), normal: "NormalMultiplier",
        roughness: &["RoughnessMin", "RoughnessMax"], specular: "Specular", tint: Some(("BaseColor_Tint", Some("BaseColor Tint"))), grade: Some("AlbedoControl"), neutral: &[],
        note: "Wind, snow, subsurface translucency and colour variation are not reproduced: the foliage is a static two-sided surface" },
    Shader { parent: "M_Foliage_ST_ST9", blends: &["BLEND_Opaque", "BLEND_Masked"], base: "ColorOpacity", packed: Some("NormalRoughness"),
        normal: "NormalMultiplier", roughness: &["RoughnessMin", "RoughnessMax"], specular: "Specular",
        tint: Some(("AlbedoTint", Some("UseColorTint"))), grade: Some("AlbedoControl"), neutral: &[],
        note: "Wind, snow, subsurface translucency, colour variation and vertex-masked layers are not reproduced: the tree is a static surface" },
    Shader { parent: "M_Foliage_ST", blends: &["BLEND_Opaque", "BLEND_Masked"], base: "Base Color Map", packed: Some("NR map"),
        normal: "NormalMultiplier", roughness: &[], specular: "Specular", tint: None, grade: None, neutral: &[],
        note: "Wind and subsurface translucency are not reproduced: the tree is a static surface" },
];

fn shader(payload: &Value) -> Option<&'static Shader> {
    let parents = payload["parents"].as_array()?;
    SHADERS.iter().find(|shader| parents.iter().any(|parent| parent["Name"] == shader.parent))
}

pub fn handles(export: &Value) -> bool {
    shader(&export["payload"]).is_some()
}

pub fn normalize_export(export: &Value) -> Result<Value> {
    let payload = &export["payload"];
    if export["schema"] != "bethesda-unreal-export-v1" || export["operation"] != "material" {
        return Err("Expected a Bethesda Unreal material export".into());
    }
    let shader = shader(payload).ok_or("No base-surface reading for this material parent")?;
    let blend = payload["blend_mode"].as_str().unwrap_or_default();
    if !shader.blends.contains(&blend) {
        return Err(format!("{} blend mode {blend} needs another recipe", shader.parent).into());
    }
    let masked = blend == "BLEND_Masked";
    let resources = payload["compiled_parameters"].as_array().filter(|r| !r.is_empty()).ok_or("Missing effective compiled parameters")?;
    let mut qualities = BTreeMap::new();
    let mut common = None;
    for resource in resources {
        let quality = resource["shader_map_id"]["QualityLevel"].as_str().ok_or("Missing quality")?;
        if qualities.insert(quality, resource["resource_hash"].clone()).is_some() {
            return Err("Duplicate compiled quality level".into());
        }
        let numeric: BTreeMap<&str, &Value> = resource["numeric_parameters"].as_array().ok_or("Missing numeric bindings")?.iter()
            .filter(|p| p["ParameterInfo"]["Association"] == "GlobalParameter")
            .filter_map(|p| Some((p["ParameterInfo"]["Name"].as_str()?, &p["Value"]))).collect();
        let scalar = |name: &str, default: f64| numeric.get(name).map_or(Some(default), |v| v.as_f64().filter(|v| v.is_finite()))
            .ok_or_else(|| format!("Invalid scalar {name}"));
        let mut textures = serde_json::Map::new();
        for binding in resource["texture_parameters"].as_array().ok_or("Missing texture bindings")? {
            let name = binding["ParameterInfo"]["Name"].as_str().unwrap_or_default();
            let (key, srgb) = if name == shader.base { ("base_color", true) } else if Some(name) == shader.packed { ("nnrm", false) } else { continue };
            let mut texture = binding["texture"].clone();
            // The packed bark map is flagged sRGB by mistake; its channels are linear like every other one.
            if key == "nnrm" && shader.grade.is_some() { texture["srgb"] = json!(false); }
            if binding["ParameterInfo"]["Association"] != "GlobalParameter" || texture["status"] != "exported" || texture["srgb"] != srgb {
                return Err(format!("Texture unavailable or wrong color space: {name}").into());
            }
            let _: super::unreal::Texture = serde_json::from_value(texture.clone())?;
            textures.insert(key.into(), texture);
        }
        if !textures.contains_key("base_color") || (shader.packed.is_some() && !textures.contains_key("nnrm")) {
            return Err(format!("Missing compiled {} texture binding", shader.parent).into());
        }
        let roughness = match shader.roughness {
            // A two-channel normal map has no roughness to read.
            _ if textures.get("nnrm").is_some_and(|t| t["format"] == "PF_BC5") => [0.8, 0.8],
            [min, max] => [scalar(min, 0.0)?, scalar(max, 1.0)?],
            _ => [0.0, 1.0],
        };
        let roughness = if shader.grade.is_some() { let scale = scalar("RoughnessMultiplier", 1.0)?; roughness.map(|r| r * scale) } else { roughness };
        let grade = shader.grade.and_then(|name| numeric.get(name)).map(|v| super::unreal_masked::vector(v)).transpose()?
            .map(|[saturation, brightness, contrast, _]| Ok::<_, String>([1.0 - f64::from(saturation) * (1.0 - scalar("BaseColorDesaturation", 0.0)?), f64::from(brightness), f64::from(contrast)]))
            .transpose()?;
        if let Some((name, value)) = shader.neutral.iter().chain(&[("Metallic", 0.0)]).find(|(name, value)| scalar(name, *value).ok() != Some(*value)) {
            return Err(format!("{} input {name} is not {value}", shader.parent).into());
        }
        let tint = shader.tint.filter(|(_, switch)| switch.is_none_or(|switch| payload["switches"][switch] == true))
            .and_then(|(name, _)| numeric.get(name)).map(|v| super::unreal_masked::vector(v)).transpose()?;
        let tint_amount = scalar("BaseColor_TintAmount", 1.0)?.clamp(0.0, 1.0);
        let tint = tint.map(|tint| tint.map(|c| (1.0 + (f64::from(c) - 1.0) * tint_amount).max(0.0)));
        let reading = json!({"textures":textures,"normal":scalar(shader.normal, 1.0)?,"specular":scalar(shader.specular, 0.5)?.min(1.0),
            "roughness":roughness,"tint":tint,"grade":grade});
        if common.as_ref().is_some_and(|c| c != &reading) {
            return Err("Quality levels disagree on the base surface".into());
        }
        common = Some(reading);
    }
    let common = common.ok_or("Missing compiled resources")?;
    let mut notes = vec![shader.note, "Metallic is 0"];
    let mut normalized = json!({"schema":"bethesda-unreal-nnrm-v2","source":export["source"],"textures":common["textures"],
        "scalars":{"Normal Strength":common["normal"],"Specular":common["specular"],"RoughnessMin":common["roughness"][0],"RoughnessMax":common["roughness"][1]},
        "metallic_range":[0.0, 0.0],"two_sided":two_sided(payload),
        "proof":{"recipe":"oblivion-base-surface-v1","parent":shader.parent,"shader_maps":qualities,"switches":payload["switches"]},
        // The base-surface reading uses no vertex colours, whatever the source shader did with them.
        "vertex_colors":"unused"});
    let desaturation = common["grade"][0].as_f64().unwrap_or(0.0);
    let brightness = common["grade"][1].as_f64().unwrap_or(1.0);
    let multiply: [f64; 3] = std::array::from_fn(|i| common["tint"][i].as_f64().unwrap_or(1.0) * brightness);
    if desaturation != 0.0 || multiply != [1.0; 3] {
        notes.push("The base-colour tint, saturation and brightness are baked into the base color");
        normalized["base_color_adjust"] = json!({"desaturation":desaturation,"multiply":multiply});
        if common["grade"].is_array() {
            notes.push("Foliage too dark without its subsurface light is brightened");
            normalized["base_color_adjust"]["minimum_luminance"] = json!(FOLIAGE_MINIMUM_LUMINANCE);
        }
    }
    if common["grade"][2].as_f64().is_some_and(|contrast| contrast != 1.0) { notes.push("The base-colour contrast is not reproduced"); }
    if masked {
        let threshold = property(payload, "OpacityMaskClipValue").map_or(Some(0.3333), Value::as_f64)
            .filter(|v| (0.0..=1.0).contains(v)).ok_or("Invalid opacity mask clip value")?;
        notes.push("The alpha test reads the base colour alpha");
        normalized["masked"] = json!({"threshold":threshold,"two_sided":normalized["two_sided"],
            "proof":{"recipe":"oblivion-base-surface-v1","parent":shader.parent,"alpha":"baseColor.a"}});
    }
    normalized["notes"] = json!(notes);
    Ok(normalized)
}

fn property<'a>(payload: &'a Value, key: &str) -> Option<&'a Value> {
    let parents = payload["parents"].as_array().map(Vec::as_slice).unwrap_or_default();
    std::iter::once(&payload["material"]).chain(parents).map(|m| &m["Properties"]["BasePropertyOverrides"][key])
        .chain(parents.last().map(|root| &root["Properties"][key]))
        .find(|value| !value.is_null())
}

fn two_sided(payload: &Value) -> bool {
    property(payload, "TwoSided").and_then(Value::as_bool).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crystal() -> Value {
        let parameter = |name: &str, value: Value| json!({"ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":name},"Value":value});
        let numeric = vec![parameter("Normal Strength", json!(1.0)), parameter("RoughnessMin", json!(0.0)), parameter("RoughnessMax", json!(0.8)),
            parameter("MetallicMax", json!(1.0)), parameter("Refraction_Value", json!(2.42)),
            parameter("BC_ColorTint", json!({"R":1.0,"G":0.25,"B":0.0,"A":1.0}))];
        let textures: Vec<_> = [("BaseColor Map", true), ("NNR Map", false), ("Refraction Noise", false)].into_iter().map(|(name, srgb)| json!({
            "ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":name},
            "texture":{"status":"exported","width":4,"height":4,"mips":1,"format":"PF_DXT1","file":format!("{name}.bin"),"bytes":8,"srgb":srgb}})).collect();
        json!({"schema":"bethesda-unreal-export-v1","operation":"material","source":"/Game/Amber","payload":{"blend_mode":"BLEND_Opaque",
            "material":{"Properties":{}},"parents":[{"Name":"MIT_Amber","Properties":{}},{"Name":"M_Prop_Crystal","Properties":{"TwoSided":false}}],
            "switches":{"Use_BCTint":true,"UseEmissiveLayers":true},
            "compiled_parameters":(["Low","Num"].map(|q| json!({"shader_map_id":{"QualityLevel":q},"resource_hash":q,"numeric_parameters":numeric,"texture_parameters":textures})))}})
    }

    #[test]
    fn gem_reads_its_base_surface_with_tint_and_drops_the_effects() {
        let export = crystal();
        let normalized = normalize_export(&export).unwrap();
        assert_eq!(normalized["textures"]["nnrm"]["file"], "NNR Map.bin");
        assert_eq!(normalized["scalars"]["RoughnessMax"], 0.8);
        assert_eq!(normalized["scalars"]["Specular"], 0.5);
        assert_eq!(normalized["metallic_range"], json!([0.0, 0.0]));
        assert_eq!(normalized["base_color_adjust"]["multiply"], json!([1.0, 0.25, 0.0]));
        assert_eq!(normalized["vertex_colors"], "unused");
        let mut translucent = export.clone();
        translucent["payload"]["blend_mode"] = json!("BLEND_Translucent");
        assert!(normalize_export(&translucent).is_err());
        let mut disagree = export;
        disagree["payload"]["compiled_parameters"][1]["numeric_parameters"][2]["Value"] = json!(0.5);
        assert!(normalize_export(&disagree).unwrap_err().to_string().contains("disagree"));
    }

    #[test]
    fn cloth_keeps_its_alpha_test_and_foliage_bakes_its_grade_and_tint() {
        let mut cloth = crystal();
        cloth["payload"]["parents"][1] = json!({"Name":"M_Char_Base","Properties":{"OpacityMaskClipValue":0.5}});
        cloth["payload"]["blend_mode"] = json!("BLEND_Masked");
        let normalized = normalize_export(&cloth).unwrap();
        assert_eq!(normalized["masked"]["threshold"], 0.5);
        assert!(normalized["base_color_adjust"].is_null(), "M_Char_Base has no tint input");
        for resource in cloth["payload"]["compiled_parameters"].as_array_mut().unwrap() {
            resource["numeric_parameters"].as_array_mut().unwrap().push(
                json!({"ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":"BaseColorMultiply"},"Value":2.0}));
        }
        assert!(normalize_export(&cloth).unwrap_err().to_string().contains("BaseColorMultiply"));
        let mut foliage = crystal();
        foliage["payload"]["parents"][1] = json!({"Name":"M_Foliage_Nanite","Properties":{"TwoSided":true}});
        for resource in foliage["payload"]["compiled_parameters"].as_array_mut().unwrap() {
            for (from, to) in [("BaseColor Map", "ALBEDO"), ("NNR Map", "NNRT MASK")] {
                for binding in resource["texture_parameters"].as_array_mut().unwrap() {
                    if binding["ParameterInfo"]["Name"] == from { binding["ParameterInfo"]["Name"] = json!(to); }
                }
            }
            resource["numeric_parameters"].as_array_mut().unwrap().push(
                json!({"ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":"AlbedoControl"},"Value":{"R":0.25,"G":0.5,"B":1.0,"A":0.0}}));
            resource["numeric_parameters"].as_array_mut().unwrap().push(
                json!({"ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":"RoughnessMultiplier"},"Value":0.5}));
        }
        let normalized = normalize_export(&foliage).unwrap();
        assert_eq!(normalized["base_color_adjust"], json!({"desaturation":0.75,"multiply":[0.5, 0.5, 0.5],"minimum_luminance":0.03}));
        assert_eq!(normalized["scalars"]["RoughnessMax"], 0.4);
        assert_eq!(normalized["two_sided"], true);
        let mut masked = foliage.clone();
        masked["payload"]["blend_mode"] = json!("BLEND_Masked");
        assert_eq!(normalize_export(&masked).unwrap()["masked"]["two_sided"], true);
        let mut tree = foliage;
        tree["payload"]["parents"][1]["Name"] = json!("M_Foliage_ST_ST9");
        tree["payload"]["switches"] = json!({"UseColorTint":true});
        for resource in tree["payload"]["compiled_parameters"].as_array_mut().unwrap() {
            for (binding, name) in resource["texture_parameters"].as_array_mut().unwrap().iter_mut().zip(["ColorOpacity", "NormalRoughness"]) {
                binding["ParameterInfo"]["Name"] = json!(name);
            }
            resource["numeric_parameters"].as_array_mut().unwrap().push(
                json!({"ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":"AlbedoTint"},"Value":{"R":1.0,"G":0.5,"B":0.25,"A":1.0}}));
        }
        let normalized = normalize_export(&tree).unwrap();
        assert_eq!(normalized["base_color_adjust"]["multiply"], json!([0.5, 0.25, 0.125]), "the tint times the brightness");
        tree["payload"]["switches"] = json!({});
        assert_eq!(normalize_export(&tree).unwrap()["base_color_adjust"]["multiply"], json!([0.5, 0.5, 0.5]));
    }
}
