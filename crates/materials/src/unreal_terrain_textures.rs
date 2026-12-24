use directxtex_native::{CP_FLAGS, DDS_FLAGS, DXGI_FORMAT, ScratchImage};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::{BTreeMap, BTreeSet}, fs, path::{Path, PathBuf}};

const PAINT: [&str; 10] = ["Mask_Ground", "Mask_Grass", "Mask_Sand", "Mask_Soil", "Mask_Path", "Mask_Pebbles", "Forest", "Swamp", "RemoveCliff", "MASK_AutoBiome"];

pub fn landscape_shader_features(hash: &str) -> Option<(bool, bool)> {
    match hash {
        "553CEAB32FF9F1EA4270B0EE86BC6732E33457F5" => Some((false, false)),
        "D67B51265453ECE5A2BAC95B05DD2D1217BE0007" => Some((true, false)),
        "D3140024D4E9085FD7EDB6309A7DF69F3C157E42" => Some((true, true)),
        _ => None,
    }
}

fn normalize_landscape(export: &Value) -> Result<Value, String> {
    if export["schema"] != "bethesda-unreal-export-v1" || export["operation"] != "landscape" {
        return Err("Expected a cooked landscape export".into());
    }
    let payload = &export["payload"];
    let components = payload["components"].as_array().ok_or("Landscape has no components")?;
    let source = payload["material_recipes"].as_array().ok_or("Landscape export lacks cooked material recipes; re-export it")?;
    let mut recipes = Vec::new();
    let mut identities = BTreeSet::new();
    for original in source {
        let material = original["material"].as_str().ok_or("Landscape material lacks identity")?;
        if !identities.insert(material) { return Err(format!("Duplicate landscape material: {material}")); }
        let hash = original["shader_hash"].as_str().ok_or("Landscape material lacks shader identity")?;
        let (swamp, path) = landscape_shader_features(hash).ok_or_else(||format!("Unverified landscape shader {hash}: {material}"))?;
        let mut parameters = serde_json::Map::new();
        let mut scalar = |name: &str| -> Result<(), String> {
            let value = original["parameters"][name].as_f64().filter(|v| v.is_finite() && v.abs() <= 1e12)
                .ok_or_else(|| format!("Missing or invalid landscape scalar {name}: {material}"))?;
            if name.ends_with("_UV1") || name.ends_with("_UV2") {
                if value <= 0.0 { return Err(format!("Landscape UV scale must be positive: {name}")); }
            }
            parameters.insert(name.into(), json!(value));
            Ok(())
        };
        for name in ["Fade Distance", "FallOff Distance", "TriplanarUV", "SnowThresholdAlpha", "SnowThresholdRange",
            "MacroVariation_Strength", "MacroVariation_DarkestTones", "MacroVariation_Middle+DarkTones", "MacroVariation_LightTones",
            "MacroVariation_UVScaling", "MacroVariation_1stUVScaling", "MacroVariation_2ndUVScaling", "MacroVariation_3rdUVScaling",
            "CliffBlendStrength", "CliffContrastInner", "CliffContrastOuter", "CliffDegree", "CliffMultiplier",
            "Snow_ColorMask_Desaturation", "Snow_ColorMask_Intensity", "Moss_ColorMask_Desaturation", "Moss_ColorMask_Intensity",
            "ShoreUp", "ShoreDown", "ShoreLineContrast", "ShoreThreshold", "ShoreUnderwaterNoiseContrast",
            "WetShoreDarkness", "WetShoreSpecular", "WetShoreRoughness", "UnderwaterSpecular",
            "FresnelPower", "FresnelCoreDarkness", "FresnelEdgeBrightness", "FadeDistanceFresnel", "FalloffDistanceFresnel"] { scalar(name)?; }
        let surfaces: Vec<_> = ["Ground", "Grass", "Sand", "Pebbles", "BurntGround", "BurntGrass", "BurntSoil", "Cliff", "Snow",
            "Dirt", "WetGrass", "Mud", "Path"].into_iter().filter(|s| match *s {
                "Dirt" | "WetGrass" | "Mud" => swamp, "Path" => path, _ => true,
            }).collect();
        for surface in &surfaces {
            for suffix in ["UV1", "NormalIntensity", "RoughnessIntensity", "Specular"] { scalar(&format!("{surface}_{suffix}"))?; }
            if !surface.starts_with("Burnt") { scalar(&format!("{surface}_UV2"))?; }
        }
        let mut colour = |name: &str| -> Result<(), String> {
            let value = &original["parameters"][name];
            let mut channels = serde_json::Map::new();
            for channel in ["R", "G", "B", "A"] {
                let number = value[channel].as_f64().filter(|v| v.is_finite() && v.abs() <= 1e12)
                    .ok_or_else(|| format!("Missing or invalid landscape colour {name}: {material}"))?;
                channels.insert(channel.into(), json!(number));
            }
            parameters.insert(name.into(), Value::Object(channels));
            Ok(())
        };
        for name in ["MacroVariation_Color", "Snow_ColorMask_ColorTint", "Moss_ColorMask_ColorTint"] { colour(name)?; }
        for surface in &surfaces {
            for suffix in ["HeightContrast", "AlbedoControl", "AlbedoTint"] { colour(&format!("{surface}_{suffix}"))?; }
        }
        for surface in ["PathForest", "PathSwamp", "PebblesSwamp"] {
            if (surface == "PebblesSwamp" && swamp) || (surface != "PebblesSwamp" && path) {
                for suffix in ["AlbedoControl", "AlbedoTint"] { colour(&format!("{surface}_{suffix}"))?; }
            }
        }
        let mut textures = serde_json::Map::new();
        for name in surfaces.iter().flat_map(|s| [format!("{s}_Albedo"), format!("{s}_NNRD")]).chain(["MacroVariation".into()]) {
            let macro_slot = if path { "UniformTexture0_30" } else if swamp { "UniformTexture0_28" } else { "UniformTexture0_22" };
            let value = &original["textures"][if name == "MacroVariation" { macro_slot } else { &name }];
            if value["status"] != "exported" || !value["srgb"].is_boolean()
                || (name.ends_with("_NNRD") && value["srgb"] != false) {
                return Err(format!("Landscape texture missing or wrong colour space: {name}"));
            }
            textures.insert(name, value.clone());
        }
        let mut paint = None;
        for component in components {
            let instances = component["material_instances"].as_array().ok_or("Landscape lacks material instances")?;
            if instances.len() != 1 { return Err("Landscape material LOD mapping is unsupported".into()); }
            if instances[0]["ObjectPath"] != material { continue; }
            let layers: BTreeSet<_> = component["layers"].as_array().ok_or("Landscape lacks paint planes")?
                .iter().filter_map(|l| l["layer_name"].as_str()).collect();
            let mapping = PAINT.map(|name| if layers.contains(name) { name } else { "" });
            if paint.is_some_and(|previous| previous != mapping) { return Err("Shared landscape material has different paint bindings".into()); }
            paint = Some(mapping);
        }
        let paint = paint.ok_or("Landscape material has no component")?;
        recipes.push(json!({"material":material,"shader_hash":hash,"parameters":parameters,"textures":textures,"paint_layers":paint}));
    }
    for component in components {
        for material in component["material_instances"].as_array().ok_or("Landscape lacks material instances")? {
            if !identities.contains(material["ObjectPath"].as_str().ok_or("Landscape material lacks path")?) {
                return Err("Landscape component has no cooked material recipe".into());
            }
        }
    }
    Ok(json!({"schema":"f4fs-external-static-landscape-v1",
        "baseline":{"rain_intensity":0,"weather_override":1,"environment_stamp_red":0},"recipes":recipes}))
}

pub fn export_landscape_materials(manifests: &[PathBuf], output: &Path, path_prefix: &str) -> Result<Value, String> {
    let mut groups = BTreeMap::<String, (Value, Vec<String>)>::new();
    let mut material_groups = BTreeMap::new();
    for manifest in manifests {
        let export = serde_json::from_slice(&source_vfs::read(manifest).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let normalized = normalize_landscape(&export)?;
        let converted = export_texture_bank(&normalized, manifest.parent().ok_or("Landscape manifest lacks parent")?, output, path_prefix)?;
        for recipe in converted["recipes"].as_array().ok_or("Missing converted landscape recipes")? {
            let mut value = recipe.clone();
            let material = value.as_object_mut().unwrap().remove("material").unwrap().as_str().unwrap().to_string();
            let key = serde_json::to_string(&value).map_err(|e| e.to_string())?;
            if let Some(previous) = material_groups.insert(material.clone(), key.clone()) {
                if previous != key { return Err(format!("Landscape material changed across exports: {material}")); }
                continue;
            }
            groups.entry(key).or_insert_with(|| (value, Vec::new())).1.push(material);
        }
    }
    if groups.is_empty() || groups.len() > 64 { return Err("Landscape requires 1..64 unique verified material recipes".into()); }
    let recipes: Vec<_> = groups.into_values().map(|(mut recipe, materials)| { recipe["materials"] = json!(materials); recipe }).collect();
    Ok(json!({"schema":"f4fs-external-static-landscape-v1",
        "baseline":{"rain_intensity":0,"weather_override":1,"environment_stamp_red":0},"recipes":recipes}))
}

#[derive(Deserialize)]
struct Texture {
    status: String,
    source: String,
    width: usize,
    height: usize,
    mips: usize,
    format: String,
    srgb: bool,
    file: String,
    bytes: u64,
    sha256: String,
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn relative_path(path: &str) -> bool {
    !path.is_empty() && !path.contains(['\\', ':'])
        && path.split('/').all(|part| !part.is_empty() && !matches!(part, "." | "..") && part.trim() == part)
}

fn encode_texture(directory: &Path, metadata: &Value) -> Result<Vec<u8>, String> {
    let texture: Texture = serde_json::from_value(metadata.clone()).map_err(|e| format!("Invalid landscape texture metadata: {e}"))?;
    if texture.status != "exported" || !texture.source.starts_with("/Game/")
        || texture.file.contains('/') || !relative_path(&texture.file)
        || texture.width == 0 || texture.height == 0 || texture.width > 8192 || texture.height > 8192
        || texture.mips == 0 || texture.mips > texture.width.max(texture.height).ilog2() as usize + 1
        || texture.sha256.len() != 64 || !texture.sha256.bytes().all(|v| v.is_ascii_hexdigit())
    {
        return Err(format!("Invalid landscape texture metadata: {}", texture.source));
    }
    let mut format = match texture.format.as_str() {
        "PF_DXT1" => DXGI_FORMAT::DXGI_FORMAT_BC1_UNORM,
        "PF_DXT3" => DXGI_FORMAT::DXGI_FORMAT_BC2_UNORM,
        "PF_DXT5" => DXGI_FORMAT::DXGI_FORMAT_BC3_UNORM,
        "PF_BC4" => DXGI_FORMAT::DXGI_FORMAT_BC4_UNORM,
        "PF_BC5" => DXGI_FORMAT::DXGI_FORMAT_BC5_UNORM,
        "PF_BC7" => DXGI_FORMAT::DXGI_FORMAT_BC7_UNORM,
        "PF_B8G8R8A8" => DXGI_FORMAT::DXGI_FORMAT_B8G8R8A8_UNORM,
        "PF_R8G8B8A8" => DXGI_FORMAT::DXGI_FORMAT_R8G8B8A8_UNORM,
        "PF_G8" => DXGI_FORMAT::DXGI_FORMAT_R8_UNORM,
        other => return Err(format!("Unsupported landscape texture format: {other}")),
    };
    if texture.srgb {
        format = format.make_srgb();
        if !format.is_srgb() { return Err(format!("No sRGB DDS format for {}", texture.format)); }
    }
    let mut image = ScratchImage::default();
    image.initialize_2d(format, texture.width, texture.height, 1, texture.mips, CP_FLAGS::CP_FLAGS_NONE)
        .map_err(|e| e.to_string())?;
    if texture.bytes != image.pixels().len() as u64 {
        return Err(format!("Landscape texture size mismatch: {}", texture.source));
    }
    let root = directory.canonicalize().map_err(|e| e.to_string())?;
    let path = directory.join(&texture.file).canonicalize().map_err(|e| e.to_string())?;
    if !path.starts_with(&root) { return Err("Landscape texture escapes its export directory".into()); }
    if fs::metadata(&path).map_err(|e| e.to_string())?.len() != texture.bytes {
        return Err(format!("Landscape texture payload length mismatch: {}", texture.source));
    }
    let bytes = source_vfs::read(path).map_err(|e| e.to_string())?;
    if !digest(&bytes).eq_ignore_ascii_case(&texture.sha256) {
        return Err(format!("Landscape texture payload SHA256 mismatch: {}", texture.source));
    }
    image.pixels_mut().copy_from_slice(&bytes);
    let dds = image.save_dds(DDS_FLAGS::DDS_FLAGS_FORCE_DX10_EXT).map_err(|e| e.to_string())?;
    let readback = ScratchImage::load_dds(dds.buffer(), DDS_FLAGS::DDS_FLAGS_NONE, None, None).map_err(|e| e.to_string())?;
    if readback.metadata() != image.metadata() || readback.pixels() != image.pixels() {
        return Err(format!("Landscape DDS readback changed texture data: {}", texture.source));
    }
    Ok(dds.buffer().to_vec())
}

pub fn export_texture_bank(recipes: &Value, input: &Path, output: &Path, path_prefix: &str) -> Result<Value, String> {
    if recipes["schema"] != "f4fs-external-static-landscape-v1" || !relative_path(path_prefix) {
        return Err("Invalid landscape texture bank schema or path prefix".into());
    }
    let mut result = recipes.clone();
    let recipes = result["recipes"].as_array_mut().filter(|v| !v.is_empty()).ok_or("Missing landscape material recipes")?;
    let mut sources = BTreeMap::<String, (Value, Value)>::new();
    for recipe in recipes {
        let textures = recipe["textures"].as_object_mut().filter(|v| !v.is_empty()).ok_or("Missing landscape material textures")?;
        for (parameter, metadata) in textures {
            let source = metadata["source"].as_str().ok_or("Missing landscape texture source identity")?.to_string();
            if parameter.ends_with("_NNRD") && metadata["srgb"] != false {
                return Err(format!("Landscape normal/roughness must be linear: {parameter}"));
            }
            if let Some((previous, converted)) = sources.get(&source) {
                if previous != metadata { return Err(format!("Conflicting landscape texture metadata: {source}")); }
                *metadata = converted.clone();
                continue;
            }
            let dds = encode_texture(input, metadata)?;
            let hash = digest(&dds);
            let file = format!("{hash}.dds");
            fs::create_dir_all(output).map_err(|e| e.to_string())?;
            let path = output.join(&file);
            if source_vfs::exists(&path) {
                if digest(&source_vfs::read(&path).map_err(|e| e.to_string())?) != hash {
                    return Err(format!("Landscape DDS cache SHA256 mismatch: {}", path.display()));
                }
            } else {
                fs::write(&path, &dds).map_err(|e| e.to_string())?;
            }
            let converted = json!({
                "source": source, "path": format!("{path_prefix}/{file}"), "sha256": hash,
                "width": metadata["width"], "height": metadata["height"], "mips": metadata["mips"],
                "format": metadata["format"], "srgb": metadata["srgb"]
            });
            sources.insert(source, (metadata.clone(), converted.clone()));
            *metadata = converted;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landscape_recipe_requires_verified_shader_and_complete_parameters() {
        let mut export = json!({"schema":"bethesda-unreal-export-v1","operation":"landscape",
            "payload":{"components":[],"material_recipes":[{"material":"/Game/Tile.1","shader_hash":"unknown"}]}});
        assert!(normalize_landscape(&export).unwrap_err().contains("Unverified landscape shader"));
        export["payload"]["material_recipes"][0]["shader_hash"] = json!("553CEAB32FF9F1EA4270B0EE86BC6732E33457F5");
        assert!(normalize_landscape(&export).unwrap_err().contains("Fade Distance"));
        export["payload"]["material_recipes"] = Value::Null;
        assert!(normalize_landscape(&export).unwrap_err().contains("re-export"));
    }

    fn metadata(input: &Path, file: &str, source: &str, format: &str, srgb: bool, bytes: &[u8]) -> Value {
        fs::write(input.join(file), bytes).unwrap();
        json!({"status":"exported", "source":source,"width":4,"height":4,"mips":3,
            "format":format,"srgb":srgb,"file":file,"bytes":bytes.len(),"sha256":digest(bytes)})
    }

    #[test]
    fn landscape_components_keep_distinct_texture_banks_and_reject_identity_conflicts() {
        let temp = tempfile::tempdir().unwrap();
        let texture = metadata(temp.path(), "surface.bin", "/Game/Surface.0", "PF_R8G8B8A8", false, &[127; 84]);
        let other = metadata(temp.path(), "other.bin", "/Game/Other.0", "PF_R8G8B8A8", false, &[63; 84]);
        let mut parameters = serde_json::Map::new();
        for name in ["Fade Distance", "FallOff Distance"].into_iter().chain(
            "TriplanarUV SnowThresholdAlpha SnowThresholdRange MacroVariation_Strength MacroVariation_DarkestTones \
            MacroVariation_Middle+DarkTones MacroVariation_LightTones MacroVariation_UVScaling MacroVariation_1stUVScaling \
            MacroVariation_2ndUVScaling MacroVariation_3rdUVScaling CliffBlendStrength CliffContrastInner CliffContrastOuter \
            CliffDegree CliffMultiplier Snow_ColorMask_Desaturation Snow_ColorMask_Intensity Moss_ColorMask_Desaturation \
            Moss_ColorMask_Intensity ShoreUp ShoreDown ShoreLineContrast ShoreThreshold ShoreUnderwaterNoiseContrast \
            WetShoreDarkness WetShoreSpecular WetShoreRoughness UnderwaterSpecular FresnelPower FresnelCoreDarkness \
            FresnelEdgeBrightness FadeDistanceFresnel FalloffDistanceFresnel".split_whitespace()) {
            parameters.insert(name.into(), json!(1));
        }
        let colour = json!({"R":1,"G":1,"B":1,"A":1});
        for name in ["MacroVariation_Color", "Snow_ColorMask_ColorTint", "Moss_ColorMask_ColorTint"] {
            parameters.insert(name.into(), colour.clone());
        }
        let mut textures = serde_json::Map::new();
        for surface in ["Ground", "Grass", "Sand", "Pebbles", "BurntGround", "BurntGrass", "BurntSoil", "Cliff", "Snow"] {
            for suffix in ["UV1", "UV2", "NormalIntensity", "RoughnessIntensity", "Specular"] {
                parameters.insert(format!("{surface}_{suffix}"), json!(1));
            }
            for suffix in ["HeightContrast", "AlbedoControl", "AlbedoTint"] {
                parameters.insert(format!("{surface}_{suffix}"), colour.clone());
            }
            for suffix in ["Albedo", "NNRD"] { textures.insert(format!("{surface}_{suffix}"), texture.clone()); }
        }
        textures.insert("UniformTexture0_22".into(), texture);
        let mut export = json!({"schema":"bethesda-unreal-export-v1","operation":"landscape","payload":{
            "components":[{"material_instances":[{"ObjectPath":"/Game/TileA.1"}],"layers":[]}],
            "material_recipes":[{"material":"/Game/TileA.1","shader_hash":"553CEAB32FF9F1EA4270B0EE86BC6732E33457F5",
                "parameters":parameters,"textures":textures}]}});
        let first = temp.path().join("first.json");
        fs::write(&first, serde_json::to_vec(&export).unwrap()).unwrap();
        export["payload"]["components"][0]["material_instances"][0]["ObjectPath"] = json!("/Game/TileB.1");
        export["payload"]["material_recipes"][0]["material"] = json!("/Game/TileB.1");
        export["payload"]["material_recipes"][0]["textures"]["Ground_Albedo"] = other;
        let second = temp.path().join("second.json");
        fs::write(&second, serde_json::to_vec(&export).unwrap()).unwrap();
        let output = temp.path().join("dds");
        let result = export_landscape_materials(&[first.clone(), second.clone(), first.clone()], &output, "Test/textures").unwrap();
        let recipes = result["recipes"].as_array().unwrap();
        assert_eq!(recipes.len(), 2);
        assert_ne!(recipes[0]["textures"]["Ground_Albedo"], recipes[1]["textures"]["Ground_Albedo"]);
        assert_eq!(recipes[0]["textures"]["Ground_NNRD"], recipes[1]["textures"]["Ground_NNRD"]);
        assert_eq!(fs::read_dir(&output).unwrap().count(), 2);
        export["payload"]["components"][0]["material_instances"][0]["ObjectPath"] = json!("/Game/TileA.1");
        export["payload"]["material_recipes"][0]["material"] = json!("/Game/TileA.1");
        fs::write(&second, serde_json::to_vec(&export).unwrap()).unwrap();
        assert!(export_landscape_materials(&[first, second], &output, "Test/textures").unwrap_err().contains("changed across exports"));
    }

    #[test]
    fn dds_bank_preserves_height_alpha_normal_roughness_and_cooked_mips() {
        let temp = tempfile::tempdir().unwrap();
        let mut base = Vec::new();
        let mut nnrd = Vec::new();
        for mip_pixels in [16, 4, 1] {
            for i in 0..mip_pixels { base.extend([23, 47, 81, i * 13]); nnrd.extend([41, 127, i * 11, 239]); }
        }
        let textures = json!({
            "Ground_Albedo":metadata(temp.path(),"base.bin","/Game/Actual/Base.0","PF_R8G8B8A8",true,&base),
            "Ground_NNRD":metadata(temp.path(),"nnrd.bin","/Game/Actual/NNRD.0","PF_R8G8B8A8",false,&nnrd)
        });
        let source = json!({"schema":"f4fs-external-static-landscape-v1","recipes":[{"material":"/Game/Tile.10","textures":textures.clone()},
            {"material":"/Game/Tile.14","textures":textures}]});
        let output = temp.path().join("dds");
        let result = export_texture_bank(&source, temp.path(), &output, "Tamriel/textures").unwrap();
        assert_eq!(fs::read_dir(&output).unwrap().count(), 2);
        for (parameter, expected, srgb) in [("Ground_Albedo", base, true), ("Ground_NNRD", nnrd, false)] {
            let descriptor = &result["recipes"][0]["textures"][parameter];
            assert_eq!(descriptor, &result["recipes"][1]["textures"][parameter]);
            let file = descriptor["path"].as_str().unwrap().rsplit('/').next().unwrap();
            let bytes = source_vfs::read(output.join(file)).unwrap();
            assert_eq!(descriptor["sha256"], digest(&bytes));
            let image = ScratchImage::load_dds(&bytes, DDS_FLAGS::DDS_FLAGS_NONE, None, None).unwrap();
            assert_eq!(image.pixels(), expected);
            assert_eq!(image.metadata().mip_levels, 3);
            assert_eq!(image.metadata().format.is_srgb(), srgb);
        }
        assert!(export_texture_bank(&source, temp.path(), &output, "../textures").is_err());
        fs::write(temp.path().join("nnrd.bin"), [0; 84]).unwrap();
        assert!(export_texture_bank(&source, temp.path(), &output, "Tamriel/textures").unwrap_err().contains("SHA256"));
    }

    #[test]
    fn compressed_bank_preserves_blocks_and_rejects_corrupt_cache() {
        let temp = tempfile::tempdir().unwrap();
        for format in ["PF_DXT5", "PF_BC7"] {
            let texture = metadata(temp.path(),"packed.bin","/Game/Actual/Packed.0",format,false,&[61; 48]);
            let source = json!({"schema":"f4fs-external-static-landscape-v1","recipes":[{"textures":{"Ground_NNRD":texture}}]});
            let output = temp.path().join(format);
            let result = export_texture_bank(&source, temp.path(), &output, "Tamriel/textures").unwrap();
            let file = result["recipes"][0]["textures"]["Ground_NNRD"]["path"].as_str().unwrap().rsplit('/').next().unwrap();
            let path = output.join(file);
            let image = ScratchImage::load_dds(&source_vfs::read(&path).unwrap(), DDS_FLAGS::DDS_FLAGS_NONE, None, None).unwrap();
            assert_eq!(image.pixels(), [61; 48]);
            fs::write(path, "corrupt cache").unwrap();
            assert!(export_texture_bank(&source, temp.path(), &output, "Tamriel/textures").unwrap_err().contains("cache SHA256"));
        }
    }
}
