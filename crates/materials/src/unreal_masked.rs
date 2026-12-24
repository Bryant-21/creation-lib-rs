use serde_json::{Value, json};
use std::{collections::BTreeMap, error::Error};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
// Static switches whose shader effect this recipe reproduces, or knowingly approximates with a note. The emissive
// switches add nothing while Emissive_Value is 0; the subsurface switches only shape scattering this recipe renders as PBR.
const SWITCHES: [&str; 12] = ["NaniteMesh", "UseNNRM", "UseNNRE", "FPSClippingFix_UseFix", "DitherOpacityMask", "UseFuzzyShading", "BaseColor Tint",
    "Emissive", "Use Texture As Emissive Color", "UseEmissiveMap", "SubSurface", "UseEmissiveAsSSSMask"];
// Active inputs that only drive weather, first-person clipping, an emissive term that Emissive_Value 0 zeroes, or
// effects this recipe approximates as an alpha test and standard PBR.
const IGNORED: [&str; 15] = ["SpecularRain", "Tilling", "Frost NormalStrength", "Glitter Amount", "Glitter Intensity", "FPSClippingFix_Enable",
    "Emissive_Intensity", "Dither_Intensity", "Fuzzy_CoreDarkness", "Fuzzy_EdgeBrightness", "Fuzzy_Power", "__SubsurfaceProfile", "SubSurface Color",
    "SSSMaskMin", "SSSMaskMax"];

pub(crate) fn vector(value: &Value) -> Result<[f32; 4]> {
    let mut result = [0.; 4];
    for (i, key) in ["R", "G", "B", "A"].iter().enumerate() {
        result[i] = value[key]
            .as_f64()
            .filter(|v| v.is_finite())
            .ok_or("Invalid material vector")? as f32;
        if !result[i].is_finite() {
            return Err("Material vector overflows float".into());
        }
    }
    Ok(result)
}

/// Any opaque or masked M_BaseMaterial instance, read from the compiled bindings every quality level must agree on.
/// The review is structural: every active input must be one this recipe maps, or the material is rejected.
pub fn normalize_export(export: &Value) -> Result<Value> {
    let payload = &export["payload"];
    let parents = payload["parents"].as_array().map(Vec::as_slice).unwrap_or_default();
    if export["schema"] != "bethesda-unreal-export-v1"
        || export["operation"] != "material"
        || !parents.iter().any(|p| p["Name"] == "M_BaseMaterial" && p["Package"] == "/Game/Materials/M_BaseMaterial")
    {
        return Err("Expected an M_BaseMaterial instance".into());
    }
    let masked = match payload["blend_mode"].as_str() {
        Some("BLEND_Opaque") => false,
        Some("BLEND_Masked") => true,
        other => return Err(format!("M_BaseMaterial blend mode {} needs another recipe", other.unwrap_or("missing")).into()),
    };
    let chain: Vec<&Value> = std::iter::once(&payload["material"]).chain(parents).collect();
    // The nearest instance override wins; the root UMaterial carries the property itself.
    let property = |key: &str| chain.iter().map(|&m| &m["Properties"]["BasePropertyOverrides"][key])
        .chain(parents.last().map(|root| &root["Properties"][key]))
        .find(|value| !value.is_null());
    // Subsurface scattering is approximated like fuzzy shading: the surface renders as standard PBR.
    let subsurface = match property("ShadingModel").and_then(Value::as_str) {
        Some("EMaterialShadingModel::MSM_Subsurface") => true,
        None if !chain.iter().any(|m| m["Properties"]["BasePropertyOverrides"]["bOverride_ShadingModel"] == true) => false,
        _ => return Err("Shading model overrides need another recipe".into()),
    };
    let two_sided = property("TwoSided").and_then(Value::as_bool).unwrap_or(false);
    let threshold = property("OpacityMaskClipValue").map_or(Some(0.3333), Value::as_f64)
        .filter(|v| (0.0..=1.0).contains(v)).ok_or("Invalid opacity mask clip value")?;
    if let Some((name, _)) = payload["switches"].as_object().into_iter().flatten()
        .find(|(name, value)| !SWITCHES.contains(&name.as_str()) || !value.is_boolean()) {
        return Err(format!("Unsupported static switch: {name}").into());
    }
    let switch = |name: &str| payload["switches"][name] == true;
    let resources = payload["compiled_parameters"]
        .as_array()
        .filter(|resources| !resources.is_empty())
        .ok_or("Missing effective compiled parameters")?;
    let mut qualities = BTreeMap::new();
    let mut common = None;
    for resource in resources {
        let quality = resource["shader_map_id"]["QualityLevel"]
            .as_str()
            .ok_or("Missing quality")?;
        if qualities.insert(quality, resource["resource_hash"].clone()).is_some() {
            return Err("Duplicate compiled quality level".into());
        }
        let mut mild_grading = None;
        let mut values = BTreeMap::new();
        for parameter in resource["numeric_parameters"]
            .as_array()
            .ok_or("Missing numeric bindings")?
        {
            let info = &parameter["ParameterInfo"];
            if info["Association"] != "GlobalParameter" || info["Index"] != -1 {
                return Err("Unsupported M_BaseMaterial parameter scope".into());
            }
            let name = info["Name"].as_str().ok_or("Missing numeric name")?;
            if values.insert(name, &parameter["Value"]).is_some() {
                return Err("Duplicate M_BaseMaterial parameter".into());
            }
        }
        for (name, expected) in [
            ("SelectionColor", [0.; 4]),
            ("UVRotation", [0.; 4]),
            ("Emissive_Value", [0.; 4]),
            ("Base Color Adjustment", [1., 1., 0., 1.]),
            ("Opacity & Emissive Adjustment", [0., 1., 0., 1.]),
        ] {
            let Some(value) = values.remove(name) else { continue };
            let value = match value.as_f64() { Some(scalar) => [scalar as f32, 0., 0., 0.], None => vector(value)? };
            // Only the opacity half (R, G) matters, and only for an alpha test: the emissive half scales a zero Emissive_Value.
            let compared = match name { "Opacity & Emissive Adjustment" if masked => 2, "Opacity & Emissive Adjustment" => 0, _ => 4 };
            if value[..compared] == expected[..compared] { continue; }
            // The grading's semantics are unknown; a mild one (G within 1±0.25, |B| <= 0.25) is left out with a note.
            if name == "Base Color Adjustment" && value[0] == 1. && value[3] == 1. && (value[1] - 1.).abs() <= 0.25 && value[2].abs() <= 0.25 {
                mild_grading = Some(value);
                continue;
            }
            return Err(format!("Unsupported {name} {value:?}").into());
        }
        let uv = values.remove("UVParameters").map_or(Ok([1., 1., 0., 0.]), vector)?;
        if uv[0] == 0. || uv[1] == 0. {
            return Err("Degenerate UV scale".into());
        }
        let tint = values.remove("BaseTint").map(vector).transpose()?;
        let mut scalars = serde_json::Map::new();
        let mut scalar = |name: &str, range: Option<f64>| -> Result<Option<f64>> {
            let Some(value) = values.remove(name) else { return Ok(None) };
            let value = value.as_f64().filter(|v| v.is_finite()).ok_or_else(|| format!("Invalid scalar {name}"))?;
            if range.is_some_and(|max| !(0. ..=max).contains(&value)) {
                return Err(format!("M_BaseMaterial scalar out of range: {name} {value}").into());
            }
            scalars.insert(name.into(), json!(value));
            Ok(Some(value))
        };
        for (name, range) in [("Normal Strength", Some(8.)), ("Specular", Some(1.)), ("RoughnessMin", None), ("RoughnessMax", None)] {
            scalar(name, range)?.ok_or_else(|| format!("Missing M_BaseMaterial parameter: {name}"))?;
        }
        let metallic = match (scalar("Metallic", Some(1.))?, scalar("MetalicMin", Some(1.))?, scalar("MetalicMax", Some(1.))?) {
            (Some(value), None, None) => [value, value],
            (None, Some(min), Some(max)) => [min, max],
            _ => return Err("Unknown compiled metallic inputs".into()),
        };
        if let Some(name) = values.keys().find(|name| !IGNORED.contains(name)) {
            return Err(format!("Unsupported active M_BaseMaterial parameter: {name}").into());
        }
        let mut textures = serde_json::Map::new();
        let mut packed = None;
        for binding in resource["texture_parameters"]
            .as_array()
            .ok_or("Missing texture bindings")?
        {
            let info = &binding["ParameterInfo"];
            if info["Association"] != "GlobalParameter" || info["Index"] != -1 {
                return Err("Unsupported M_BaseMaterial texture scope".into());
            }
            let name = info["Name"].as_str().ok_or("Missing texture name")?;
            if name == "None" {
                continue;
            }
            let (key, srgb) = match name {
                "BaseColor Map" => ("base_color", true),
                "NNRM Map" | "NNRE Map" => ("nnrm", false),
                _ => return Err(format!("Unsupported compiled texture input: {name}").into()),
            };
            if key == "nnrm" { packed = Some(name); }
            let texture = &binding["texture"];
            if texture["status"] != "exported" || texture["srgb"] != srgb {
                return Err(format!("Texture unavailable or wrong color space: {name}").into());
            }
            let _: super::unreal::Texture = serde_json::from_value(texture.clone())?;
            if textures.insert(key.into(), texture.clone()).is_some() {
                return Err("Duplicate base color or packed normal texture".into());
            }
        }
        if textures.len() != 2 {
            return Err("Missing compiled base/NNRM texture binding".into());
        }
        // NNRE alpha is an emissive mask, never metallic; Emissive_Value 0 (checked above) leaves it unused.
        if packed == Some("NNRE Map") && metallic[0] != metallic[1] {
            return Err("NNRE alpha cannot drive a metallic range".into());
        }
        let result = json!({"scalars":scalars,"textures":textures,"metallic":metallic,"uv":uv,"tint":tint,"packed":packed,"grading":mild_grading});
        if common.as_ref().is_some_and(|c| c != &result) {
            return Err("Quality levels disagree on the dry surface inputs".into());
        }
        common = Some(result);
    }
    let common = common.ok_or("Missing compiled resources")?;
    let mut notes = vec!["Rain, frost and glitter inputs use their dry defaults"];
    if switch("UseFuzzyShading") { notes.push("Fuzzy (cloth) shading is rendered as standard PBR"); }
    if switch("Emissive") { notes.push("The emissive term is off: Emissive_Value is 0"); }
    if subsurface { notes.push("Subsurface scattering is rendered as standard PBR"); }
    if !common["grading"].is_null() { notes.push("A mild Base Color Adjustment grade (base_color_grading) is not reproduced"); }
    if common["packed"] == "NNRE Map" { notes.push("NNRE alpha (emissive mask) is unused because Emissive_Value is 0"); }
    let mut normalized = json!({"schema":"bethesda-unreal-nnrm-v2","source":export["source"],"textures":common["textures"],
        "scalars":common["scalars"],"metallic_range":common["metallic"],"uv":common["uv"],"two_sided":two_sided,
        "proof":{"recipe":"oblivion-base-compiled-v1","shader_maps":qualities,"switches":payload["switches"]},
        // Mesh vertex colours only feed the blood and dirt masks, and a material with any of those inputs active was rejected above.
        "vertex_colors":"unused","base_color_grading":common["grading"]});
    // Under an overlay a white tint is not neutral: it brightens.
    if let Some(tint) = common["tint"].as_array() {
        notes.push("BaseTint is baked into the base color as an overlay");
        normalized["base_color_adjust"] = json!({"desaturation":0.0,"multiply":[1.0, 1.0, 1.0],"overlay_tint":[tint[0], tint[1], tint[2], 1.0]});
    }
    if masked {
        normalized["masked"] = json!({"threshold":threshold,"two_sided":two_sided,"proof":{"recipe":"oblivion-base-compiled-v1",
            "shader_maps":qualities,"weather":{"rain":0,"snow":0},"alpha":"lerp(adjustment.r,adjustment.g,baseColor.a)","normal":"two-sided flip"}});
    }
    normalized["notes"] = json!(notes);
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn masked_compiled_bindings_override_inactive_authored_values() {
        let vector = |v: [f64; 4]| json!({"R":v[0],"G":v[1],"B":v[2],"A":v[3]});
        let mut parameters = Vec::new();
        for (name, value) in [
            ("SelectionColor", vector([0.; 4])),
            ("UVParameters", vector([1., 1., 0., 0.])),
            ("Base Color Adjustment", vector([1., 1., 0., 1.])),
            ("Opacity & Emissive Adjustment", vector([0., 1., 0., 1.])),
            ("UVRotation", json!(0)),
            ("Emissive_Value", json!(0)),
            ("Normal Strength", json!(0.8)),
            ("Metallic", json!(0.2)),
            ("Specular", json!(0.5)),
            ("RoughnessMin", json!(0.1)),
            ("RoughnessMax", json!(0.9)),
        ] {
            parameters.push(json!({"ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":name},"Value":value}));
        }
        let textures:Vec<_> = [("BaseColor Map",true),("NNRM Map",false)].into_iter().map(|(name,srgb)|json!({"ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":name},"texture":{"status":"exported","width":4,"height":4,"mips":1,"format":"PF_DXT1","file":format!("{srgb}.bin"),"bytes":8,"srgb":srgb}})).collect();
        let resources:Vec<_> = ["Low","Medium","Num"].iter().map(|quality|json!({"shader_map_id":{"QualityLevel":quality},"resource_hash":format!("{quality}-hash"),"numeric_parameters":parameters,"texture_parameters":textures})).collect();
        let mut export = json!({"schema":"bethesda-unreal-export-v1","operation":"material","source":"/Game/Test","payload":{"blend_mode":"BLEND_Masked","material":{"Properties":{"BasePropertyOverrides":{"TwoSided":true,"BlendMode":"EBlendMode::BLEND_Masked","OpacityMaskClipValue":0.3333}}},"parents":[{"Name":"M_BaseMaterial","Package":"/Game/Materials/M_BaseMaterial"}],"scalars":{"DetailNormalStrength":7},"compiled_parameters":resources}});
        let normalized = normalize_export(&export).unwrap();
        assert_eq!(normalized["scalars"]["Normal Strength"], 0.8);
        assert_eq!(normalized["metallic_range"], json!([0.2, 0.2]));
        assert_eq!(normalized["masked"]["threshold"], 0.3333);
        assert_eq!(normalized["masked"]["two_sided"], true);
        assert_eq!(
            serde_json::from_str::<Value>(&serde_json::to_string(&normalized).unwrap()).unwrap(),
            normalized
        );
        export["payload"]["compiled_parameters"][1]["numeric_parameters"][6]["Value"] = json!(0.7);
        assert!(normalize_export(&export).is_err());
    }

    fn opaque_preset_chain() -> Value {
        let vector = |v: [f64; 4]| json!({"R":v[0],"G":v[1],"B":v[2],"A":v[3]});
        let parameters: Vec<_> = [
            ("SelectionColor", vector([0.; 4])), ("UVParameters", vector([2., 3., 0.5, 0.])), ("UVRotation", json!(0)),
            ("Base Color Adjustment", vector([1., 1., 0., 1.])), ("Emissive_Value", json!(0)), ("Normal Strength", json!(1.)),
            ("MetalicMin", json!(0.)), ("MetalicMax", json!(1.)), ("Specular", json!(0.5)), ("SpecularRain", json!(0.1)),
            ("RoughnessMin", json!(-1.5)), ("RoughnessMax", json!(1.2)), ("FPSClippingFix_Enable", json!(1.)),
        ].into_iter().map(|(name, value)| json!({"ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":name},"Value":value})).collect();
        let textures: Vec<_> = [("BaseColor Map", true), ("NNRM Map", false), ("None", true)].into_iter().map(|(name, srgb)| json!({
            "ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":name},
            "texture":{"status":"exported","width":4,"height":4,"mips":1,"format":"PF_DXT1","file":format!("{srgb}.bin"),"bytes":8,"srgb":srgb}})).collect();
        json!({"schema":"bethesda-unreal-export-v1","operation":"material","source":"/Game/Door","payload":{"blend_mode":"BLEND_Opaque",
            "material":{"Properties":{"TextureParameterValues":[{"ParameterInfo":{"Name":"ORM Map"}}]}},
            "parents":[{"Name":"MIC_T_BaseMaterial_FPSClippingFix_UseNNRM","Properties":{}},{"Name":"M_BaseMaterial","Package":"/Game/Materials/M_BaseMaterial","Properties":{"TwoSided":false}}],
            "switches":{"UseNNRM":true,"FPSClippingFix_UseFix":true,"NaniteMesh":true},
            "compiled_parameters":(["Low","Num"].map(|q| json!({"shader_map_id":{"QualityLevel":q},"resource_hash":q,"numeric_parameters":parameters,"texture_parameters":textures})))}})
    }

    #[test]
    fn opaque_switch_preset_chain_uses_compiled_inputs_and_keeps_out_of_range_roughness() {
        let mut export = opaque_preset_chain();
        let normalized = normalize_export(&export).unwrap();
        assert!(normalized["masked"].is_null());
        assert_eq!(normalized["metallic_range"], json!([0.0, 1.0]));
        assert_eq!(normalized["scalars"]["RoughnessMin"], -1.5);
        assert_eq!(normalized["uv"], json!([2.0, 3.0, 0.5, 0.0]));
        assert_eq!(normalized["two_sided"], false);
        assert!(normalized["base_color_adjust"].is_null());
        let parameters = &mut export["payload"]["compiled_parameters"][1]["numeric_parameters"];
        parameters.as_array_mut().unwrap().push(json!({"ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":"BaseTint"},
            "Value":{"R":0.5,"G":1.0,"B":1.0,"A":1.0}}));
        assert!(normalize_export(&export).unwrap_err().to_string().contains("disagree"));
        let tint = export["payload"]["compiled_parameters"][1]["numeric_parameters"][13].clone();
        export["payload"]["compiled_parameters"][0]["numeric_parameters"].as_array_mut().unwrap().push(tint);
        assert_eq!(normalize_export(&export).unwrap()["base_color_adjust"]["overlay_tint"], json!([0.5, 1.0, 1.0, 1.0]));
    }

    #[test]
    fn emissive_switches_with_a_zero_emissive_value_keep_the_dry_surface() {
        let mut export = opaque_preset_chain();
        export["payload"]["switches"]["Emissive"] = json!(true);
        export["payload"]["switches"]["Use Texture As Emissive Color"] = json!(true);
        for resource in export["payload"]["compiled_parameters"].as_array_mut().unwrap() {
            let parameters = resource["numeric_parameters"].as_array_mut().unwrap();
            for (name, value) in [("Emissive_Intensity", json!(1.0)), ("Opacity & Emissive Adjustment", json!({"R":0.0,"G":1.0,"B":0.0,"A":0.03}))] {
                parameters.push(json!({"ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":name},"Value":value}));
            }
        }
        let normalized = normalize_export(&export).unwrap();
        assert_eq!(normalized["vertex_colors"], "unused");
        assert!(normalized["notes"].as_array().unwrap().iter().any(|note| note.as_str().unwrap().contains("Emissive_Value is 0")));
        let opacity = export["payload"]["compiled_parameters"][0]["numeric_parameters"].as_array().unwrap().len() - 1;
        for resource in export["payload"]["compiled_parameters"].as_array_mut().unwrap() {
            resource["numeric_parameters"][opacity]["Value"]["R"] = json!(0.5);
        }
        assert!(normalize_export(&export).is_ok(), "an opaque surface never reads the opacity half");
        export["payload"]["blend_mode"] = json!("BLEND_Masked");
        assert!(normalize_export(&export).unwrap_err().to_string().contains("Opacity & Emissive Adjustment"));
    }

    #[test]
    fn subsurface_and_a_mild_grade_render_as_standard_pbr_with_notes() {
        let mut export = opaque_preset_chain();
        export["payload"]["material"]["Properties"]["BasePropertyOverrides"] =
            json!({"bOverride_ShadingModel":true,"ShadingModel":"EMaterialShadingModel::MSM_Subsurface"});
        export["payload"]["switches"]["SubSurface"] = json!(true);
        export["payload"]["switches"]["UseEmissiveAsSSSMask"] = json!(true);
        for resource in export["payload"]["compiled_parameters"].as_array_mut().unwrap() {
            for parameter in resource["numeric_parameters"].as_array_mut().unwrap() {
                if parameter["ParameterInfo"]["Name"] == "Base Color Adjustment" {
                    parameter["Value"] = json!({"R":1.0,"G":1.1,"B":0.1,"A":1.0});
                }
            }
            resource["numeric_parameters"].as_array_mut().unwrap().push(
                json!({"ParameterInfo":{"Association":"GlobalParameter","Index":-1,"Name":"SSSMaskMax"},"Value":1.0}));
        }
        let normalized = normalize_export(&export).unwrap();
        let notes = normalized["notes"].to_string();
        assert!(notes.contains("Subsurface") && notes.contains("Base Color Adjustment grade"));
        assert_eq!(normalized["base_color_grading"][1].as_f64().unwrap() as f32, 1.1);
        export["payload"]["material"]["Properties"]["BasePropertyOverrides"]["ShadingModel"] = json!("EMaterialShadingModel::MSM_Unlit");
        assert!(normalize_export(&export).unwrap_err().to_string().contains("Shading model"));
    }

    #[test]
    fn opaque_chain_rejects_unmapped_inputs_with_reasons() {
        let mut export = opaque_preset_chain();
        export["payload"]["switches"]["UseBurningEffect"] = json!(true);
        assert!(normalize_export(&export).unwrap_err().to_string().contains("UseBurningEffect"));
        let mut export = opaque_preset_chain();
        export["payload"]["compiled_parameters"][0]["texture_parameters"][0]["ParameterInfo"]["Name"] = json!("Detail Normal Map");
        assert!(normalize_export(&export).unwrap_err().to_string().contains("Detail Normal Map"));
        let mut export = opaque_preset_chain();
        export["payload"]["compiled_parameters"][0]["numeric_parameters"][3]["Value"] = json!({"R":1.0,"G":0.5,"B":-0.3,"A":1.0});
        assert!(normalize_export(&export).unwrap_err().to_string().contains("Base Color Adjustment"));
        let mut export = opaque_preset_chain();
        export["payload"]["blend_mode"] = json!("BLEND_Translucent");
        assert!(normalize_export(&export).is_err());
        let mut export = opaque_preset_chain();
        export["payload"]["compiled_parameters"][0]["texture_parameters"][1]["ParameterInfo"]["Name"] = json!("NNRE Map");
        export["payload"]["compiled_parameters"][1]["texture_parameters"][1]["ParameterInfo"]["Name"] = json!("NNRE Map");
        assert!(normalize_export(&export).unwrap_err().to_string().contains("NNRE"));
    }
}
