use directxtex_native::{CP_FLAGS, DDS_FLAGS, DXGI_FORMAT, ScratchImage, TEX_FILTER_FLAGS};
use crate::{
    base::BaseHeader,
    bgsm::{self, BGSM_SIGNATURE, BgsmData},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, error::Error, fs, path::Path};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
pub(super) struct Texture {
    width: usize,
    height: usize,
    mips: usize,
    format: String,
    srgb: bool,
    // Planning exports describe textures without pixel files; load_texture rejects a missing file or size.
    #[serde(default)]
    file: String,
    #[serde(default)]
    bytes: u64,
}

#[derive(Deserialize)]
struct Manifest {
    schema: String,
    source: String,
    metallic_range: [f32; 2],
    scalars: BTreeMap<String, f32>,
    textures: BTreeMap<String, Texture>,
    #[serde(default)]
    masked: Option<Masked>,
    #[serde(default)]
    uv: Option<[f32; 4]>,
    #[serde(default)]
    two_sided: bool,
    #[serde(default)]
    base_color_adjust: Option<BaseColorAdjust>,
    #[serde(default)]
    notes: Vec<String>,
    #[serde(default)]
    window: Option<crate::unreal_windows::Window>,
}

#[derive(Deserialize, serde::Serialize)]
struct BaseColorAdjust {
    desaturation: f32,
    multiply: [f32; 3],
    #[serde(default)]
    minimum_luminance: f32,
    #[serde(default)]
    maximum_luminance: Option<f32>,
    /// `BaseTint` and its amount: overlaid on the texture before the multiply, with the desaturation last.
    #[serde(default)]
    overlay_tint: Option<[f32; 4]>,
}

#[derive(Deserialize)]
struct Masked {
    threshold: f32,
    two_sided: bool,
}

impl Manifest {
    fn scalar(&self, name: &str, max: f32) -> Result<f32> {
        let value = *self
            .scalars
            .get(name)
            .ok_or_else(|| format!("Missing scalar: {name}"))?;
        if !value.is_finite() || !(0.0..=max).contains(&value) {
            return Err(format!("Invalid scalar {name}: {value}").into());
        }
        Ok(value)
    }

    fn finite(&self, name: &str) -> Result<f32> {
        self.scalars.get(name).copied().filter(|v| v.is_finite()).ok_or_else(|| format!("Missing or invalid scalar: {name}").into())
    }
}

pub(super) fn srgb_to_linear(value: u8) -> f32 {
    let c = f32::from(value) / 255.0;
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

pub(super) fn linear_to_srgb(c: f32) -> u8 {
    let c = c.clamp(0.0, 1.0);
    let s = if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
    (s * 255.0).round() as u8
}

pub(super) fn mix(a: f32, b: f32, t: f32) -> f32 { a + (b - a) * t }

pub(super) fn overlay(base: f32, tint: f32) -> f32 {
    if base < 0.5 { 2.0 * base * tint } else { 1.0 - 2.0 * (1.0 - base) * (1.0 - tint) }
}

/// UE Desaturation node (default luminance factors) and a per-channel multiply, in linear space.
fn adjust_base_color(pixels: &mut [u8], adjust: &BaseColorAdjust) {
    let decode: Vec<f32> = (0..=255u8).map(srgb_to_linear).collect();
    let luminance = |c: [f32; 3]| c[0] * 0.3 + c[1] * 0.59 + c[2] * 0.11;
    let adjusted = |pixel: &[u8]| {
        let linear = [0, 1, 2].map(|c| decode[usize::from(pixel[c])]);
        let multiplied = |color: [f32; 3]| [0, 1, 2].map(|c| color[c] * adjust.multiply[c]);
        let desaturated = |color: [f32; 3]| { let gray = luminance(color); color.map(|c| c + (gray - c) * adjust.desaturation) };
        match adjust.overlay_tint {
            Some(tint) => desaturated(multiplied([0, 1, 2].map(|c| mix(linear[c], overlay(linear[c], tint[c]), tint[3])))),
            None => multiplied(desaturated(linear)),
        }
    };
    let mean = if adjust.minimum_luminance > 0.0 || adjust.maximum_luminance.is_some() {
        pixels.chunks_exact(4).map(|pixel| f64::from(luminance(adjusted(pixel)))).sum::<f64>() as f32 / (pixels.len() / 4) as f32
    } else { 0.0 };
    let gain = match adjust.maximum_luminance {
        Some(maximum) if mean > maximum => maximum / mean,
        _ if mean > 0.0 => (adjust.minimum_luminance / mean).max(1.0),
        _ => 1.0,
    };
    for pixel in pixels.chunks_exact_mut(4) {
        let color = adjusted(pixel);
        for channel in 0..3 { pixel[channel] = linear_to_srgb(color[channel] * gain); }
    }
}

pub(super) fn load_texture(directory: &Path, texture: &Texture, key: &str) -> Result<ScratchImage> {
    if texture.file.is_empty() || texture.file.contains(['/', '\\', ':']) || texture.file == "." || texture.file == ".."
        || texture.srgb != (key == "base_color")
        || texture.width == 0
        || texture.height == 0
        || texture.width > 8192
        || texture.height > 8192
        || texture.mips == 0
        || texture.mips > texture.width.max(texture.height).ilog2() as usize + 1
    {
        return Err(format!("Invalid texture metadata: {key}").into());
    }
    let format = match texture.format.as_str() {
        "PF_DXT1" => DXGI_FORMAT::DXGI_FORMAT_BC1_UNORM,
        "PF_DXT5" => DXGI_FORMAT::DXGI_FORMAT_BC3_UNORM,
        "PF_BC5" => DXGI_FORMAT::DXGI_FORMAT_BC5_UNORM,
        "PF_B8G8R8A8" => DXGI_FORMAT::DXGI_FORMAT_B8G8R8A8_UNORM,
        "PF_BC7" => DXGI_FORMAT::DXGI_FORMAT_BC7_UNORM,
        other => return Err(format!("Unsupported texture format: {other}").into()),
    };
    let mut image = ScratchImage::default();
    image.initialize_2d(
        format,
        texture.width,
        texture.height,
        1,
        texture.mips,
        CP_FLAGS::CP_FLAGS_NONE,
    )?;
    let path = directory.join(&texture.file);
    if texture.bytes != image.pixels().len() as u64 || fs::metadata(&path)?.len() != texture.bytes {
        return Err(format!("Texture payload size mismatch: {key}").into());
    }
    image.pixels_mut().copy_from_slice(&source_vfs::read(path)?);
    Ok(image)
}

fn rmaos(pixel: &[u8], roughness: [f32; 2], metallic: [f32; 2], f0: f32) -> [u8; 4] {
    let byte = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    [
        byte(roughness[0] + f32::from(pixel[2]) / 255.0 * (roughness[1] - roughness[0])),
        byte(metallic[0] + f32::from(pixel[3]) / 255.0 * (metallic[1] - metallic[0])),
        255,
        byte(f0),
    ]
}

pub(super) fn top_mip_rgba(image: &ScratchImage) -> Result<ScratchImage> {
    let top = image.image(0, 0, 0).ok_or("Missing texture top mip")?;
    // DirectXTex refuses a conversion to the image's own format.
    if top.format == DXGI_FORMAT::DXGI_FORMAT_R8G8B8A8_UNORM {
        let mut copy = ScratchImage::default();
        copy.initialize_from_image(top, false, CP_FLAGS::CP_FLAGS_NONE)?;
        return Ok(copy);
    }
    Ok(if top.format.is_compressed() {
        top.decompress(DXGI_FORMAT::DXGI_FORMAT_R8G8B8A8_UNORM)?
    } else {
        top.convert(DXGI_FORMAT::DXGI_FORMAT_R8G8B8A8_UNORM, TEX_FILTER_FLAGS::TEX_FILTER_FORCE_NON_WIC, 0.5)?
    })
}

/// Envelope version of the `.pbrm` files; Fusion Shaders reads this version only with its OpenPBR value names.
pub const PBRM_VERSION: u32 = 6;

fn pbrm_document(prefix: &str, normal_strength: f32, f0: f32) -> Value {
    let ior = (1.0 + f0.sqrt()) / (1.0 - f0.sqrt());
    json!({
        "schema": "FO4.PBRM.Material", "schemaVersion": PBRM_VERSION, "shader": "Standard",
        "requirements": {"standard.primaryUv": 1, "standard.openPbrNames": 1},
        "settings": {
            "Transparency/Composition": {"mode": "Opaque", "alpha": 1.0},
            "Shading/Core": {"twoSided": false}
        },
        "primaryUv": {
            "primaryBaseColor": {"enabled": true, "path": format!("{prefix}_d.dds"),
                "values": {"base_color_override": false, "geometry_opacity_override": true, "geometry_opacity": 1.0}},
            "primaryNormal": {"enabled": true, "path": format!("{prefix}_n.dds"),
                "values": {"geometry_normal_override": false, "geometry_normal_strength": normal_strength, "geometry_height_in_blue": false}},
            "primaryRmaos": {"enabled": true, "path": format!("{prefix}_rmaos.dds"),
                "values": {"specular_roughness_override": false, "base_metalness_override": false, "ambient_occlusion_override": false,
                    "specular_weight_override": true, "specular_weight": 1.0}},
            "primarySpecularColor": {"enabled": false, "values": {"specular_ior": ior}}
        }
    })
}

pub(super) fn material(prefix: &str) -> BgsmData {
    BgsmData {
        header: BaseHeader {
            signature: BGSM_SIGNATURE,
            version: 2,
            tile_u: true,
            tile_v: true,
            u_scale: 1.0,
            v_scale: 1.0,
            alpha: 1.0,
            alpha_blend_mode1: 6,
            alpha_blend_mode2: 7,
            alpha_test_ref: 128,
            zbuffer_write: true,
            zbuffer_test: true,
            env_mapping: Some(false),
            env_mapping_mask_scale: Some(1.0),
            ..Default::default()
        },
        DiffuseTexture: format!("{prefix}_d.dds"),
        NormalTexture: format!("{prefix}_n.dds"),
        SpecularEnabled: true,
        SpecularColor: [1.0; 3],
        SpecularMult: 1.0,
        Smoothness: 0.5,
        FresnelPower: 5.0,
        ReceiveShadows: true,
        CastShadows: true,
        GrayscaleToPaletteScale: 1.0,
        ..Default::default()
    }
}

pub fn convert_nnrm(input: &Path, output: &Path, prefix: &str) -> Result<()> {
    convert_nnrm_file(&input.join("manifest.json"), output, prefix)
}

fn packed_metallic(payload: &Value) -> Result<bool> {
    let resources = std::iter::once(&payload["material"]).chain(payload["parents"].as_array().into_iter().flatten())
        .filter_map(|material| material["LoadedMaterialResources"].as_array()).find(|resources| !resources.is_empty())
        .ok_or("Missing compiled material bindings; re-export with the updated Unreal reader")?;
    let mut packed = None;
    for resource in resources {
        let uniforms = &resource["LoadedShaderMap"]["Content"]["MaterialCompilationOutput"]["UniformExpressionSet"];
        let textures = uniforms["UniformTextureParameters"].as_array().ok_or("Missing compiled texture bindings")?;
        let mut names = std::collections::BTreeSet::new();
        for group in textures {
            for texture in group.as_array().ok_or("Invalid compiled texture group")? {
                let info = &texture["ParameterInfo"];
                let name = info["Name"].as_str().ok_or("Missing compiled texture parameter name")?;
                if name == "None" { continue; }
                if info["Association"] != "GlobalParameter" || !matches!(name, "BaseColor Map" | "NNRM Map") {
                    return Err(format!("Unsupported compiled texture input: {name}").into());
                }
                names.insert(name);
            }
        }
        if !names.contains("BaseColor Map") || !names.contains("NNRM Map") { return Err("Missing compiled base/NNRM texture binding".into()); }
        let numeric = uniforms["UniformNumericParameters"].as_array().ok_or("Missing compiled numeric bindings")?;
        let has = |name| numeric.iter().any(|p| p["ParameterInfo"]["Name"] == name);
        let mode = match (has("Metallic"), has("MetalicMin"), has("MetalicMax")) {
            (true, false, false) => false,
            (false, true, true) => true,
            _ => return Err("Unknown compiled metallic inputs".into()),
        };
        if packed.replace(mode).is_some_and(|previous| previous != mode) { return Err("Material quality levels disagree on metallic inputs".into()); }
    }
    packed.ok_or_else(|| "No compiled material bindings".into())
}

/// An additive, unlit material is light (a glow or an energy shell), not a surface any PBR material can hold.
pub fn effect_overlay(export: &Value) -> bool {
    let payload = &export["payload"];
    let parents = payload["parents"].as_array().map(Vec::as_slice).unwrap_or_default();
    let shading = std::iter::once(&payload["material"]).chain(parents).map(|m| &m["Properties"]["BasePropertyOverrides"]["ShadingModel"])
        .chain(parents.last().map(|root| &root["Properties"]["ShadingModel"])).find(|value| !value.is_null());
    payload["blend_mode"] == "BLEND_Additive" && shading.is_some_and(|value| value == "EMaterialShadingModel::MSM_Unlit")
}

pub fn normalize_export(export: &Value, recipe: &str) -> Result<Value> {
    if export["schema"] != "bethesda-unreal-export-v1" || export["operation"] != "material" {
        return Err("Expected a Bethesda Unreal material export".into());
    }
    if !matches!(recipe, "oblivion-base-nnrm-v1" | "oblivion-base-masked-dry-v1" | "oblivion-layer-stack-v1" | "oblivion-auto-v1") {
        return Err(format!("Unsupported Unreal material recipe: {recipe}").into());
    }
    let payload = &export["payload"];
    let auto = recipe == "oblivion-auto-v1";
    let has_parent = |name: &str| payload["parents"].as_array().is_some_and(|parents| parents.iter().any(|parent| parent["Name"] == name));
    if recipe == "oblivion-layer-stack-v1" || auto && has_parent("M_Layered_Base") {
        if !auto {
            return crate::unreal_layers::normalize_export(export);
        }
        // A reviewed stack the full recipe cannot hold (e.g. more than 14 textures) still has a base layer.
        let reviewed = crate::unreal_layers::reviewed(export).then(|| crate::unreal_layers::normalize_export(export));
        return reviewed.and_then(Result::ok).map_or_else(|| crate::unreal_layers::normalize_dominant_layer(export), Ok);
    }
    if recipe == "oblivion-base-masked-dry-v1" || auto && has_parent("M_BaseMaterial") {
        return crate::unreal_masked::normalize_export(export);
    }
    if auto && crate::unreal_surface::handles(export) {
        return crate::unreal_surface::normalize_export(export);
    }
    if auto {
        let parents: Vec<_> = payload["parents"].as_array().into_iter().flatten().filter_map(|p| p["Name"].as_str()).collect();
        return Err(format!("No material recipe for parent {}", parents.last().unwrap_or(&"(none)")).into());
    }
    let properties = &payload["material"]["Properties"];
    if payload["blend_mode"] != "BLEND_Opaque" || properties["Parent"]["ObjectPath"] != "/Game/Materials/M_BaseMaterial.0" {
        return Err("The NNRM recipe only supports opaque M_BaseMaterial instances".into());
    }
    if properties["BasePropertyOverrides"].as_object().is_some_and(|overrides| overrides.iter()
        .any(|(key, value)| key.starts_with("bOverride_") && value.as_bool() == Some(true))) {
        return Err("Material base-property overrides require another recipe".into());
    }
    let packed = packed_metallic(payload)?;
    for (kind, allowed) in [
        ("TextureParameterValues", &["BaseColor Map", "NNRM Map", "NNRE Map"][..]),
        ("ScalarParameterValues", &["Normal Strength", "Metallic", "MetalicMin", "MetalicMax", "RoughnessMin", "RoughnessMax", "Specular", "RefractionDepthBias"][..]),
        ("VectorParameterValues", &[][..]),
    ] {
        for parameter in properties[kind].as_array().into_iter().flatten() {
            let info = &parameter["ParameterInfo"];
            if info["Association"] != "EMaterialParameterAssociation::GlobalParameter"
                || !allowed.contains(&info["Name"].as_str().unwrap_or_default()) {
                return Err(format!("Unsupported {kind} override: {}", info["Name"]).into());
            }
        }
    }
    if payload["switches"].as_object().is_some_and(|switches| switches.iter().any(|(key, value)|
        !matches!(key.as_str(), "NaniteMesh" | "UseNNRM" | "UseNNRE") || !value.is_boolean())) {
        return Err("Material static switches require another recipe".into());
    }
    if payload["scalars"]["RefractionDepthBias"].as_f64().is_some_and(|value| value != 0.0) {
        return Err("Refraction depth bias requires another recipe".into());
    }
    let mut textures = serde_json::Map::new();
    for (parameter, key) in [("BaseColor Map", "base_color"), ("NNRM Map", "nnrm")] {
        let texture = &payload["textures"][parameter];
        if texture["status"] != "exported" {
            return Err(format!("Required texture could not be exported: {parameter}").into());
        }
        textures.insert(key.into(), texture.clone());
    }
    let scalar = |name: &str| payload["scalars"][name].as_f64().ok_or_else(|| format!("Missing scalar: {name}"));
    let metallic_range = if packed { [scalar("MetalicMin")?, scalar("MetalicMax")?] } else { [scalar("Metallic")?; 2] };
    Ok(json!({"schema": "bethesda-unreal-nnrm-v2", "source": export["source"], "metallic_range":metallic_range,
        "scalars": payload["scalars"], "textures": textures}))
}

pub fn convert_nnrm_file(manifest_path: &Path, output: &Path, prefix: &str) -> Result<()> {
    let input = manifest_path.parent().ok_or("Manifest requires a parent directory")?;
    convert_nnrm_manifest(&serde_json::from_slice(&source_vfs::read(manifest_path)?)?, input, output, prefix)
}

fn write_material(bgsm_path: &Path, bgsm: &BgsmData, document: &Value) -> Result<Vec<u8>> {
    fs::write(bgsm_path, bgsm::write(bgsm))?;
    let payload = serde_json::to_vec_pretty(document)?;
    let mut envelope = b"PBRM".to_vec();
    envelope.extend_from_slice(&PBRM_VERSION.to_le_bytes());
    envelope.extend_from_slice(&u32::try_from(payload.len())?.to_le_bytes());
    envelope.extend_from_slice(&payload);
    fs::write(bgsm_path.with_extension("pbrm"), &envelope)?;
    Ok(payload)
}

/// Alpha test reference of `write_foliage_cards`; the atlas alpha is the covered share of a texel.
pub const FOLIAGE_ALPHA_TEST: u8 = 85;

/// Scales each smaller mip's alpha so as much of it passes the alpha test as of the first, or foliage thins out with distance.
fn keep_alpha_coverage(chain: &mut [(u32, u32, Vec<u8>)], threshold: u8) {
    let passing = |pixels: &[u8], scale: f32| pixels.chunks_exact(4).filter(|p| f32::from(p[3]) * scale >= f32::from(threshold)).count() as f32
        / (pixels.len() / 4) as f32;
    let Some((first, rest)) = chain.split_first_mut() else { return };
    let wanted = passing(&first.2, 1.0);
    for (_, _, pixels) in rest {
        let (mut low, mut high) = (0.25, 8.0);
        for _ in 0..12 {
            let middle = (low + high) / 2.0;
            if passing(pixels, middle) < wanted { low = middle } else { high = middle }
        }
        for pixel in pixels.chunks_exact_mut(4) { pixel[3] = (f32::from(pixel[3]) * high).min(255.0) as u8; }
    }
}

/// Writes the alpha-tested material of a square atlas of baked foliage cards (RGBA8 base colour, tangent normal and
/// RMAOS) below the `data` folder.
pub fn write_foliage_cards(data: &Path, prefix: &str, two_sided: bool, size: u32, base: &[u8], normal: &[u8], rmaos: &[u8]) -> Result<()> {
    let textures = data.join("Textures").join(prefix);
    let materials = data.join("Materials").join(prefix);
    for path in [&textures, &materials] { fs::create_dir_all(path.parent().ok_or("Invalid foliage card prefix")?)?; }
    let texture_path = |suffix: &str| data.join(format!("Textures/{prefix}_{suffix}.dds"));
    let mut chain = directxtex_native::rgba8_mip_flood_chain(size, size, base)?;
    keep_alpha_coverage(&mut chain, FOLIAGE_ALPHA_TEST);
    let gpu = |levels: &[(u32, u32, &[u8])], srgb: bool| directxtex_native::compress_bc7_gpu_batch(levels, srgb);
    fs::write(texture_path("d"), directxtex_native::encode_dds_from_rgba8_chain(&chain, "BC7_UNORM", true, Some(&gpu))?)?;
    directxtex_native::write_dds_rgba_image(&texture_path("n"), size, size, normal, "BC5_UNORM", true)?;
    directxtex_native::write_dds_rgba_image_gpu(&texture_path("rmaos"), size, size, rmaos, "BC7_UNORM", true, true)?;
    let f0 = rmaos.chunks_exact(4).map(|p| f64::from(p[3])).sum::<f64>() / (rmaos.len() / 4) as f64 / 255.0;
    let mut bgsm = material(prefix);
    bgsm.header.alpha_test = true;
    bgsm.header.alpha_test_ref = FOLIAGE_ALPHA_TEST;
    bgsm.header.two_sided = two_sided;
    let mut document = pbrm_document(prefix, 1.0, f0 as f32);
    document["settings"]["Transparency/Composition"] = json!({"mode":"Alpha Test", "alphaSource":"Base Color A", "alpha":1.0,
        "threshold":f64::from(FOLIAGE_ALPHA_TEST) / 255.0});
    document["settings"]["Shading/Core"]["twoSided"] = json!(two_sided);
    document["primaryUv"]["primaryBaseColor"]["values"]["geometry_opacity_override"] = json!(false);
    write_material(&data.join(format!("Materials/{prefix}.bgsm")), &bgsm, &document)?;
    Ok(())
}

pub fn convert_nnrm_manifest(normalized: &Value, input: &Path, output: &Path, prefix: &str) -> Result<()> {
    if prefix.is_empty() || prefix.contains(['\\', ':']) || prefix.split('/').any(|p| p.is_empty() || p == "." || p == "..") {
        return Err("Material prefix must be a relative asset path".into());
    }
    if normalized["schema"] == "bethesda-unreal-layer-stack-v1" {
        return crate::unreal_layers::convert(normalized, input, output, prefix);
    }
    let manifest: Manifest = serde_json::from_value(normalized.clone())?;
    if manifest.schema != "bethesda-unreal-nnrm-v2" {
        return Err("Re-export the material with compiled bindings (normalized NNRM schema v2 required)".into());
    }
    if manifest.masked.as_ref().is_some_and(|masked| !masked.threshold.is_finite() || !(0.0..=1.0).contains(&masked.threshold)) {
        return Err("Invalid alpha test threshold".into());
    }
    // Out-of-range or reversed endpoints are kept: like the shader, rmaos saturates lerp(min, max, texel) per pixel.
    let roughness = [manifest.finite("RoughnessMin")?, manifest.finite("RoughnessMax")?];
    let metallic = manifest.metallic_range;
    if metallic[0] > metallic[1] || metallic.iter().any(|v| !v.is_finite() || !(0.0..=1.0).contains(v)) {
        return Err("Unsupported metallic range".into());
    }
    if manifest.uv.is_some_and(|uv| uv.iter().any(|v| !v.is_finite()) || uv[0] == 0.0 || uv[1] == 0.0) {
        return Err("Invalid UV transform".into());
    }
    if manifest.base_color_adjust.as_ref().is_some_and(|adjust| !(-2.0..=1.0).contains(&adjust.desaturation)
        || adjust.multiply.iter().any(|m| !(0.0..=32.0).contains(m)) || adjust.overlay_tint.iter().flatten().any(|v| !v.is_finite())) {
        return Err("Unsupported base color adjustment".into());
    }
    let normal_strength = manifest.scalar("Normal Strength", 8.0)?;
    let f0 = manifest.scalar("Specular", 1.0)? * 0.08;
    let texture = |key: &str| {
        manifest
            .textures
            .get(key)
            .ok_or_else(|| format!("Missing texture: {key}"))
    };
    let (base, packed) = match &manifest.window {
        Some(window) => {
            let (color, packed) = window.bake(&|key, srgb| load_texture(input, texture(key)?, if srgb { "base_color" } else { "linear" }))?;
            (color, Some(packed))
        }
        None => (load_texture(input, texture("base_color")?, "base_color")?,
            manifest.textures.get("nnrm").map(|packed| top_mip_rgba(&load_texture(input, packed, "nnrm")?)).transpose()?),
    };
    let alpha_coverage = if let Some(masked) = &manifest.masked {
        let pixels = top_mip_rgba(&base)?;
        let discarded = pixels.pixels().chunks_exact(4).filter(|pixel| f32::from(pixel[3]) / 255.0 < masked.threshold).count();
        Some(json!({"pixels": pixels.pixels().len() / 4, "discarded": discarded,
            "retained": pixels.pixels().len() / 4 - discarded, "threshold": masked.threshold}))
    } else { None };
    let mut baked = None;
    let mut reencoded = None;
    if let Some(adjust) = &manifest.base_color_adjust {
        let mut pixels = top_mip_rgba(&base)?;
        adjust_base_color(pixels.pixels_mut(), adjust);
        baked = Some(pixels);
    } else if base.metadata().mip_levels != base.metadata().width.max(base.metadata().height).ilog2() as usize + 1 {
        let mips = top_mip_rgba(&base)?.generate_mip_maps(TEX_FILTER_FLAGS::TEX_FILTER_SRGB | TEX_FILTER_FLAGS::TEX_FILTER_FORCE_NON_WIC, 0)?;
        let mut offset = 0;
        let chain: Vec<_> = (0..mips.metadata().mip_levels).map(|level| {
            let image = mips.image(level, 0, 0).ok_or("Missing generated mip")?;
            let range = offset..offset + image.slice_pitch;
            offset = range.end;
            if image.row_pitch != image.width * 4 || range.end > mips.pixels().len() { return Err("Unexpected generated mip layout".into()); }
            Ok((image.width as u32, image.height as u32, mips.pixels()[range].to_vec()))
        }).collect::<Result<_>>()?;
        // DirectXTex's single-threaded CPU BC7 encoder dominated material import; the GPU encoder (ISPC fallback) writes the same format.
        let gpu = |levels: &[(u32, u32, &[u8])], srgb: bool| directxtex_native::compress_bc7_gpu_batch(levels, srgb);
        reencoded = Some(directxtex_native::encode_dds_from_rgba8_chain(&chain, "BC7_UNORM", true, Some(&gpu))?);
    }
    // A surface with no packed map is flat with constant roughness and metallic.
    const FLAT: [u8; 64] = { let mut p = [255u8; 64]; let mut i = 0; while i < 64 { p[i] = 128; p[i + 1] = 128; i += 4; } p };
    let (width, height, pixels): (u32, u32, &[u8]) = match &packed {
        Some(packed) => (packed.metadata().width as u32, packed.metadata().height as u32, packed.pixels()),
        None if roughness[0] == roughness[1] && metallic[0] == metallic[1] => (4, 4, &FLAT),
        None => return Err("Missing texture: nnrm".into()),
    };
    let mut normals = Vec::with_capacity(pixels.len());
    let mut masks = Vec::with_capacity(pixels.len());
    let mut minimum = [255u8; 4];
    let mut maximum = [0u8; 4];
    for pixel in pixels.chunks_exact(4) {
        normals.extend_from_slice(&[pixel[0], pixel[1], 255, 255]);
        masks.extend_from_slice(&rmaos(pixel, roughness, metallic, f0));
        for channel in 0..4 {
            minimum[channel] = minimum[channel].min(pixel[channel]);
            maximum[channel] = maximum[channel].max(pixel[channel]);
        }
    }
    // create_dir deliberately refuses an existing output directory instead of overwriting assets.
    fs::create_dir(output)?;
    fs::create_dir_all(output.join("Textures").join(prefix).parent().ok_or("Invalid texture prefix")?)?;
    fs::create_dir_all(output.join("Materials").join(prefix).parent().ok_or("Invalid material prefix")?)?;
    let texture_path = |suffix: &str| output.join(format!("Textures/{prefix}_{suffix}.dds"));
    if let Some(pixels) = &baked {
        directxtex_native::write_dds_rgba_image_gpu(&texture_path("d"), pixels.metadata().width as u32,
            pixels.metadata().height as u32, pixels.pixels(), "BC7_UNORM", true, true)?;
    } else if let Some(dds) = &reencoded {
        fs::write(texture_path("d"), dds)?;
    } else {
        fs::write(texture_path("d"), base.save_dds(DDS_FLAGS::DDS_FLAGS_NONE)?.buffer())?;
    }
    directxtex_native::write_dds_rgba_image(
        &texture_path("n"),
        width,
        height,
        &normals,
        "BC5_UNORM",
        true,
    )?;
    directxtex_native::write_dds_rgba_image_gpu(
        &texture_path("rmaos"),
        width,
        height,
        &masks,
        "BC7_UNORM",
        true,
        true,
    )?;
    let bgsm_path = output.join(format!("Materials/{prefix}.bgsm"));
    let mut bgsm = material(prefix);
    let mut document = pbrm_document(prefix, normal_strength, f0);
    if let Some(uv) = manifest.uv {
        [bgsm.header.u_scale, bgsm.header.v_scale, bgsm.header.u_offset, bgsm.header.v_offset] = uv;
    }
    bgsm.header.two_sided = manifest.two_sided;
    document["settings"]["Shading/Core"]["twoSided"] = json!(manifest.two_sided);
    if let Some(masked) = &manifest.masked {
        bgsm.header.alpha_test = true;
        bgsm.header.alpha_test_ref = (masked.threshold * 255.0).floor() as u8;
        bgsm.header.two_sided = masked.two_sided;
        document["settings"]["Transparency/Composition"] = json!({"mode":"Alpha Test", "alphaSource":"Base Color A", "alpha":1.0, "threshold":masked.threshold});
        document["settings"]["Shading/Core"]["twoSided"] = json!(masked.two_sided);
        document["primaryUv"]["primaryBaseColor"]["values"]["geometry_opacity_override"] = json!(false);
        document["sourceProof"] = normalized["masked"]["proof"].clone();
    }
    let payload = write_material(&bgsm_path, &bgsm, &document)?;
    fs::write(output.join("material.pbrm.json"), payload)?;
    let parsed = bgsm::parse(&source_vfs::read(&bgsm_path)?)?;
    if parsed.header.version != 2
        || parsed.DiffuseTexture.trim_end_matches('\0') != material(prefix).DiffuseTexture
        || parsed.NormalTexture.trim_end_matches('\0') != material(prefix).NormalTexture
    {
        return Err("BGSM read-back mismatch".into());
    }
    let mut checks = BTreeMap::new();
    for suffix in ["d", "n", "rmaos"] {
        let path = texture_path(suffix);
        let probe = directxtex_native::read_dds_probe(&path)?;
        directxtex_native::read_dds_rgba_image(&path)?;
        checks.insert(
            suffix,
            json!({"width": probe.width, "height": probe.height,
            "mips": probe.mip_levels, "dxgi_format": probe.dxgi_format}),
        );
    }
    fs::write(
        output.join("conversion.json"),
        serde_json::to_vec_pretty(&json!({
            "source": manifest.source, "status": "experimental-static-material",
            "roughness_range": roughness, "metallic_range": metallic, "normal_strength": normal_strength,
            "dielectric_f0": f0, "source_nnrm_min_rgba": minimum, "source_nnrm_max_rgba": maximum,
            "dds_readback": checks, "alpha_coverage": alpha_coverage,
            "uv_scale_offset": manifest.uv, "base_color_adjust": manifest.base_color_adjust, "recipe_notes": manifest.notes,
            "channel_mapping": ["RG tangent normal; roughness lerp(min,max,B)",
                "Metallic uses the compiled scalar or lerp(MetalicMin,MetalicMax,A)"],
            "assumptions": [
                "Normal RG orientation/strength matches Fusion; AO defaults to 1",
                "Complete base-color mip chains are preserved; incomplete chains are regenerated with sRGB filtering",
                "Weather/frost and dynamic effects are not reproduced"]
        }))?,
    )?;
    println!(
        "Wrote and read back DDS + BGSM, and generated PBRM: {}",
        output.display()
    );
    println!("Experimental channel mapping; validate the PBRM with Fusion's parser before use.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foliage_too_dark_without_its_translucency_is_brightened_in_its_own_hue() {
        let mut pixels = [200u8, 220, 100, 255, 100, 110, 50, 7].to_vec();
        adjust_base_color(&mut pixels, &BaseColorAdjust { desaturation: 0.0, multiply: [0.01; 3], minimum_luminance: 0.03, maximum_luminance: None, overlay_tint: None });
        assert!(pixels[1] > 50 && pixels[1] > pixels[0] && pixels[0] > pixels[2] && pixels[7] == 7, "{pixels:?}");
        let mut bright = [200u8, 220, 100, 255].to_vec();
        adjust_base_color(&mut bright, &BaseColorAdjust { desaturation: 0.0, multiply: [1.0; 3], minimum_luminance: 0.03, maximum_luminance: None, overlay_tint: None });
        assert_eq!(bright, [200, 220, 100, 255]);
    }

    #[test]
    fn smaller_mips_keep_the_share_of_texels_that_pass_the_alpha_test() {
        let mut base = vec![0u8; 64 * 64 * 4];
        // Single-texel needles: averaging alone drops every one of them below the threshold.
        for (index, pixel) in base.chunks_exact_mut(4).enumerate() { if index % 64 % 4 == 0 { pixel[3] = 255; } }
        let mut chain = directxtex_native::rgba8_mip_flood_chain(64, 64, &base).unwrap();
        let passing = |pixels: &[u8]| pixels.chunks_exact(4).filter(|p| p[3] >= FOLIAGE_ALPHA_TEST).count() * 4 / pixels.len();
        assert_eq!(passing(&chain[2].2), 0);
        keep_alpha_coverage(&mut chain, FOLIAGE_ALPHA_TEST);
        assert!(chain[1..4].iter().all(|level| level.2.chunks_exact(4).any(|p| p[3] >= FOLIAGE_ALPHA_TEST)));
    }

    #[test]
    fn export_adapter_requires_exported_textures_and_supported_scalar_semantics() {
        let mut export = json!({"schema":"bethesda-unreal-export-v1", "operation":"material", "source":"/Game/Material",
            "payload":{"blend_mode":"BLEND_Opaque", "material":{"Properties":{
                "Parent":{"ObjectPath":"/Game/Materials/M_BaseMaterial.0"}}},
                "scalars":{"RefractionDepthBias":0.0,"Metallic":0.7,"MetalicMin":0.2,"MetalicMax":0.9}, "switches":{"NaniteMesh":true},
                "textures":{"BaseColor Map":{"status":"exported"}, "NNRM Map":{"status":"exported"}}}});
        let resources = json!([{"LoadedShaderMap":{"Content":{"MaterialCompilationOutput":{"UniformExpressionSet":{
            "UniformTextureParameters":[[
                {"ParameterInfo":{"Name":"BaseColor Map","Association":"GlobalParameter"}},
                {"ParameterInfo":{"Name":"NNRM Map","Association":"GlobalParameter"}}
            ]], "UniformNumericParameters":[{"ParameterInfo":{"Name":"Metallic"}}]
        }}}}}]);
        assert!(normalize_export(&export, "oblivion-base-nnrm-v1").is_err());
        export["payload"]["material"]["LoadedMaterialResources"] = resources;
        assert_eq!(normalize_export(&export, "oblivion-base-nnrm-v1").unwrap()["metallic_range"], json!([0.7,0.7]));
        export["payload"]["scalars"]["RefractionDepthBias"] = json!(1.0);
        assert!(normalize_export(&export, "oblivion-base-nnrm-v1").is_err());
        export["payload"]["scalars"]["RefractionDepthBias"] = json!(0.0);
        export["payload"]["textures"]["NNRM Map"]["status"] = json!("unsupported");
        assert!(normalize_export(&export, "oblivion-base-nnrm-v1").is_err());
        export["payload"]["textures"]["NNRM Map"]["status"] = json!("exported");
        export["payload"]["material"]["Properties"]["TextureParameterValues"] = json!([{
            "ParameterInfo":{"Name":"NNRE Map","Association":"EMaterialParameterAssociation::GlobalParameter"}}]);
        export["payload"]["switches"] = json!({"UseNNRE":true,"UseNNRM":true});
        let uniforms = &mut export["payload"]["material"]["LoadedMaterialResources"][0]["LoadedShaderMap"]["Content"]["MaterialCompilationOutput"]["UniformExpressionSet"];
        uniforms["UniformNumericParameters"] = json!([{"ParameterInfo":{"Name":"MetalicMin"}},{"ParameterInfo":{"Name":"MetalicMax"}}]);
        assert_eq!(normalize_export(&export, "oblivion-base-nnrm-v1").unwrap()["metallic_range"], json!([0.2,0.9]));
        export["payload"]["material"]["LoadedMaterialResources"][0]["LoadedShaderMap"]["Content"]["MaterialCompilationOutput"]["UniformExpressionSet"]
            ["UniformTextureParameters"][0][0]["ParameterInfo"]["Name"] = json!("NNRE Map");
        assert!(normalize_export(&export, "oblivion-base-nnrm-v1").is_err());
    }

    #[test]
    fn packed_channel_remap_endpoints_and_midpoint() {
        assert_eq!(
            rmaos(&[23, 45, 0, 0], [0.1, 1.0], [0.0, 1.0], 0.04),
            [26, 0, 255, 10]
        );
        assert_eq!(
            rmaos(&[23, 45, 255, 255], [0.1, 1.0], [0.0, 0.5], 0.04),
            [255, 128, 255, 10]
        );
        assert_eq!(
            rmaos(&[23, 45, 128, 128], [0.1, 1.0], [0.0, 1.0], 0.04),
            [141, 128, 255, 10]
        );
        assert_eq!(rmaos(&[23,45,0,0], [0.0,1.0], [0.7,0.7], 0.04)[1], 179);
        assert_eq!(rmaos(&[23,45,0,255], [0.0,1.0], [0.2,0.9], 0.04)[1], 230);
    }

    #[test]
    fn bc5_detail_normal_preserves_both_channels() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("detail.bin"), [64,64,0,0,0,0,0,0,128,128,0,0,0,0,0,0]).unwrap();
        let texture = Texture { width:4, height:4, mips:1, format:"PF_BC5".into(), srgb:false,
            file:"detail.bin".into(), bytes:16 };
        let image = load_texture(directory.path(), &texture, "normal").unwrap();
        let rgba = top_mip_rgba(&image).unwrap();
        assert!(rgba.pixels().chunks_exact(4).all(|pixel| pixel == [64,128,0,255]));
    }

    #[test]
    fn rejects_bad_texture_metadata_and_truncated_payload() {
        let directory = tempfile::tempdir().unwrap();
        let mut texture = Texture {
            width: 4,
            height: 4,
            mips: 1,
            format: "PF_BC7".into(),
            srgb: false,
            file: "../nnrm.bin".into(),
            bytes: 16,
        };
        assert!(load_texture(directory.path(), &texture, "nnrm").is_err());
        texture.file = "nnrm.bin".into();
        texture.width = 0;
        assert!(load_texture(directory.path(), &texture, "nnrm").is_err());
        texture.width = 4;
        fs::write(directory.path().join("nnrm.bin"), [0u8; 15]).unwrap();
        assert!(load_texture(directory.path(), &texture, "nnrm").is_err());
    }

    #[test]
    fn uncompressed_virtual_texture_input_preserves_channels_and_builds_srgb_mips() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path();
        let base: Vec<u8> = (0..16).flat_map(|i| {
            let value = if i % 2 == 0 { 0 } else { 255 };
            [value, value, value, 255]
        }).collect();
        fs::write(input.join("base.bin"), base).unwrap();
        fs::write(input.join("nnrm.bin"), [64, 128, 128, 255].repeat(16)).unwrap();
        let texture = |file: &str, srgb| json!({"width":4,"height":4,"mips":1,
            "format":"PF_B8G8R8A8","srgb":srgb,"file":file,"bytes":64});
        fs::write(input.join("manifest.json"), serde_json::to_vec(&json!({
            "schema":"bethesda-unreal-nnrm-v2", "source":"/Game/Test", "metallic_range":[0.0,1.0],
            "scalars":{"RoughnessMin":0.0,"RoughnessMax":1.0,"MetalicMin":0.0,"MetalicMax":1.0,
                "Metallic":1.0,"Normal Strength":1.0,"Specular":0.5},
            "textures":{"base_color":texture("base.bin",true),"nnrm":texture("nnrm.bin",false)}
        })).unwrap()).unwrap();
        let output = input.join("out");
        convert_nnrm(input, &output, "test").unwrap();
        let evidence: Value = serde_json::from_slice(&source_vfs::read(output.join("conversion.json")).unwrap()).unwrap();
        assert_eq!(evidence["source_nnrm_min_rgba"], json!([128,128,64,255]));
        for suffix in ["d", "n", "rmaos"] {
            assert_eq!(evidence["dds_readback"][suffix]["mips"], 3);
        }
        let mips = directxtex_native::read_dds_mips_rgba8(&output.join("Textures/test_d.dds")).unwrap();
        assert!((185..=190).contains(&mips.mips[2].2[0]), "sRGB-filtered average: {:?}", mips.mips[2].2);
    }

    #[test]
    fn masked_conversion_preserves_cutout_alpha_and_two_sided_state() {
        let root = tempfile::tempdir().unwrap();
        let base: Vec<u8> = (0..16).flat_map(|i| [80, 100, 120, if i < 8 { 0 } else { 255 }]).collect();
        fs::write(root.path().join("base.bin"), base).unwrap();
        fs::write(root.path().join("nnrm.bin"), [64, 128, 128, 255].repeat(16)).unwrap();
        let texture = |file: &str, srgb| json!({"width":4,"height":4,"mips":1,
            "format":"PF_B8G8R8A8","srgb":srgb,"file":file,"bytes":64});
        let manifest = json!({"schema":"bethesda-unreal-nnrm-v2", "source":"/Game/MaskedTest", "metallic_range":[0.0,0.0],
            "masked":{"threshold":0.3333,"two_sided":true},
            "scalars":{"RoughnessMin":0.0,"RoughnessMax":1.0,"Normal Strength":1.0,"Specular":0.5},
            "textures":{"base_color":texture("base.bin",true),"nnrm":texture("nnrm.bin",false)}});
        let output = root.path().join("Data");
        convert_nnrm_manifest(&manifest, root.path(), &output, "masked").unwrap();
        let bgsm = bgsm::parse(&source_vfs::read(output.join("Materials/masked.bgsm")).unwrap()).unwrap();
        assert!(bgsm.header.alpha_test && bgsm.header.two_sided);
        let document: Value = serde_json::from_slice(&source_vfs::read(output.join("material.pbrm.json")).unwrap()).unwrap();
        assert_eq!(document["settings"]["Transparency/Composition"]["mode"], "Alpha Test");
        assert_eq!(document["primaryUv"]["primaryBaseColor"]["values"]["geometry_opacity_override"], false);
        let ior = document["primaryUv"]["primarySpecularColor"]["values"]["specular_ior"].as_f64().unwrap();
        assert!((ior - 1.5).abs() < 1e-5, "Specular 0.5 is F0 0.04, IOR 1.5: {ior}");
        let mips = directxtex_native::read_dds_mips_rgba8(&output.join("Textures/masked_d.dds")).unwrap();
        let alpha: Vec<_> = mips.mips[0].2.chunks_exact(4).map(|pixel| pixel[3]).collect();
        assert_eq!(alpha, (0..16).map(|i| if i < 8 {0} else {255}).collect::<Vec<_>>());
        let evidence: Value = serde_json::from_slice(&source_vfs::read(output.join("conversion.json")).unwrap()).unwrap();
        assert_eq!(evidence["alpha_coverage"]["discarded"], 8);
        assert_eq!(evidence["alpha_coverage"]["retained"], 8);
    }

    #[test]
    fn a_layer_tint_is_overlaid_and_only_then_desaturated() {
        let mut pixels = [100, 100, 100, 255, 200, 200, 200, 255];
        adjust_base_color(&mut pixels, &BaseColorAdjust { desaturation: 0.5, multiply: [1.0; 3], minimum_luminance: 0.0, maximum_luminance: None, overlay_tint: Some([0.25, 0.5, 1.0, 1.0]) });
        assert!(pixels.iter().zip([86u8, 99, 120, 255, 181, 199, 229, 255]).all(|(a, b)| a.abs_diff(b) <= 1), "{pixels:?}");
        let mut plaster = [200, 200, 200, 255, 188, 188, 188, 255];
        adjust_base_color(&mut plaster, &BaseColorAdjust { desaturation: 0.0, multiply: [2.0; 3], minimum_luminance: 0.0, maximum_luminance: Some(0.5), overlay_tint: None });
        assert!(plaster[0].abs_diff(193) <= 1 && plaster[4].abs_diff(182) <= 1, "a base brighter than white keeps its detail: {plaster:?}");
    }

    #[test]
    fn bakes_base_color_adjustment_and_keeps_uv_tiling_and_saturated_roughness() {
        let root = tempfile::tempdir().unwrap();
        // B8G8R8A8 source: mid-grey (sRGB 188 is ~0.5 linear); NNRM roughness texel 0 and 255 in alternate pixels.
        fs::write(root.path().join("base.bin"), [188, 188, 188, 255].repeat(16)).unwrap();
        fs::write(root.path().join("nnrm.bin"), (0..16).flat_map(|i| [if i % 2 == 0 { 0 } else { 255 }, 128, 128, 255]).collect::<Vec<u8>>()).unwrap();
        let texture = |file: &str, srgb| json!({"width":4,"height":4,"mips":1,"format":"PF_B8G8R8A8","srgb":srgb,"file":file,"bytes":64});
        let manifest = json!({"schema":"bethesda-unreal-nnrm-v2", "source":"/Game/Wall", "metallic_range":[0.0,0.0],
            "scalars":{"RoughnessMin":-1.5,"RoughnessMax":1.2,"Normal Strength":1.0,"Specular":0.5},
            "uv":[4.0,2.0,0.5,0.0], "two_sided":true, "notes":["Flattened to base layer 0"],
            "base_color_adjust":{"desaturation":0.0,"multiply":[0.5,1.0,2.5]},
            "textures":{"base_color":texture("base.bin",true),"nnrm":texture("nnrm.bin",false)}});
        let output = root.path().join("Data");
        convert_nnrm_manifest(&manifest, root.path(), &output, "wall").unwrap();
        let base = directxtex_native::read_dds_rgba_image(&output.join("Textures/wall_d.dds")).unwrap();
        let pixel = &base.rgba[..4];
        assert!(pixel[0].abs_diff(137) <= 3 && pixel[1].abs_diff(188) <= 3 && pixel[2] >= 252, "{pixel:?}");
        let rmaos = directxtex_native::read_dds_rgba_image(&output.join("Textures/wall_rmaos.dds")).unwrap();
        let roughness: Vec<_> = rmaos.rgba.chunks_exact(4).map(|p| p[0]).collect();
        assert!(roughness.iter().all(|r| *r <= 2 || *r >= 253) && roughness.iter().any(|r| *r <= 2), "{roughness:?}");
        let bgsm = bgsm::parse(&source_vfs::read(output.join("Materials/wall.bgsm")).unwrap()).unwrap();
        assert_eq!([bgsm.header.u_scale, bgsm.header.v_scale, bgsm.header.u_offset], [4.0, 2.0, 0.5]);
        assert!(bgsm.header.two_sided && !bgsm.header.alpha_test);
        let evidence: Value = serde_json::from_slice(&source_vfs::read(output.join("conversion.json")).unwrap()).unwrap();
        assert_eq!(evidence["recipe_notes"][0], "Flattened to base layer 0");
        let mut bad = manifest.clone();
        bad["base_color_adjust"]["multiply"][0] = json!(-1.0);
        assert!(convert_nnrm_manifest(&bad, root.path(), &root.path().join("bad"), "wall").is_err());
    }
}
