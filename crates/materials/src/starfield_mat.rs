//! Loose Starfield `.mat` (JSON `BSComponentDB2` object graph) writer.
//!
//! Format contract: `bacup/docs/starfield_target/R5-mat-format.md`. The emitted shape is one found in the 48,745-file
//! vanilla corpus. Vanilla ships materials only in a compiled `materialsbeta.cdb`, so BACUP emits loose `.mat` files.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::bgsm;
use crate::cdb::bethesda_crc32;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MatTextures {
    pub color: String,
    /// `None` when the FO4 material has no normal map: the model default stays flat.
    pub normal: Option<String>,
    pub rough: String,
    pub metal: String,
    pub ao: Option<String>,
    pub emissive: Option<String>,
    /// Slot 2, from the `_d` alpha: alpha-tested, blended and decal materials.
    pub opacity: Option<String>,
    pub height: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShaderModel {
    #[default]
    Standard,
    Decal,
    Vegetation,
    /// `1LayerEffect`: lit forward effect (BGEM with effect lighting).
    Effect,
    /// `1LayerEffectEmissive`: unlit/emissive effect, the common BGEM case.
    EffectEmissive,
    EffectGlass,
    BodySkin,
    Hair,
    Eye,
    /// `Invisible`: a root with no layers, for FO4 materials with no diffuse (blank decals).
    Invisible,
}

impl ShaderModel {
    fn import(self) -> &'static str {
        match self {
            ShaderModel::Standard => SHADER_MODEL_IMPORT,
            ShaderModel::Decal => "Data\\MATERIALS\\Layered\\ShaderModels\\1LayerStandardDecal.mat",
            ShaderModel::Vegetation => "Data\\MATERIALS\\Layered\\ShaderModels\\VegetationTranslucent1Layer.mat",
            ShaderModel::Effect => "Data\\MATERIALS\\Layered\\ShaderModels\\1LayerEffect.mat",
            ShaderModel::EffectEmissive => "Data\\MATERIALS\\Layered\\ShaderModels\\1LayerEffectEmissive.mat",
            ShaderModel::EffectGlass => "Data\\MATERIALS\\Layered\\ShaderModels\\1LayerEffectGlass.mat",
            ShaderModel::BodySkin => "Data\\MATERIALS\\Layered\\ShaderModels\\BodySkin1Layer.mat",
            ShaderModel::Hair => "Data\\MATERIALS\\Layered\\ShaderModels\\Hair1Layer.mat",
            ShaderModel::Eye => "Data\\MATERIALS\\Layered\\ShaderModels\\Eye1Layer.mat",
            ShaderModel::Invisible => "Data\\MATERIALS\\Layered\\ShaderModels\\Invisible.mat",
        }
    }

    pub fn is_effect(self) -> bool {
        matches!(self, ShaderModel::Effect | ShaderModel::EffectEmissive | ShaderModel::EffectGlass)
    }

    /// Layer / Material / TextureSet / UVStream ids of the shader model's own sub-objects, read from vanilla
    /// `materials/layered/shadermodels/*.mat`.
    fn parents(self) -> [&'static str; 4] {
        match self {
            ShaderModel::Standard => [LAYER_PARENT, MATERIAL_PARENT, TEXTURESET_PARENT, UVSTREAM_PARENT],
            ShaderModel::Decal => [
                "res:94EF28C7:0005EA72:A577170D",
                "res:94EF28CC:0005EA72:A577170D",
                "res:94EF28CD:0005EA72:A577170D",
                "res:94EF28CB:0005EA72:A577170D",
            ],
            ShaderModel::Vegetation => [
                "res:6C182F47:0005E297:A06346EA",
                "res:6C182FC8:0005E297:A06346EA",
                "res:6C18301C:0005E297:A06346EA",
                "res:6C182F85:0005E297:A06346EA",
            ],
            ShaderModel::Effect => [
                "res:38E43B17:0005AED1:A06346EA",
                "res:38E43B87:0005AED1:A06346EA",
                "res:38E43BCB:0005AED1:A06346EA",
                "res:38E43B5F:0005AED1:A06346EA",
            ],
            ShaderModel::EffectEmissive => [
                "res:8423FFAD:0005AED3:A06346EA",
                "res:84240012:0005AED3:A06346EA",
                "res:8424006B:0005AED3:A06346EA",
                "res:8423FFEA:0005AED3:A06346EA",
            ],
            ShaderModel::EffectGlass => [
                "res:33D545F5:0005AEE5:A06346EA",
                "res:33D54658:0005AEE5:A06346EA",
                "res:33D54695:0005AEE5:A06346EA",
                "res:33D54634:0005AEE5:A06346EA",
            ],
            ShaderModel::BodySkin => [
                "res:F63137DE:0005CEA4:A2097F1F",
                "res:F77EEAAA:0005CEA4:A2097F1F",
                "res:F9130D79:0005CEA4:A2097F1F",
                "res:F706BEB0:0005CEA4:A2097F1F",
            ],
            ShaderModel::Hair => [
                "res:73A03105:0005B209:A06346EA",
                "res:73A03173:0005B209:A06346EA",
                "res:73A031B4:0005B209:A06346EA",
                "res:73A03147:0005B209:A06346EA",
            ],
            ShaderModel::Eye => [
                "res:6D980B8A:0005B105:A06346EA",
                "res:6D980DF7:0005B105:A06346EA",
                "res:6D980FFC:0005B105:A06346EA",
                "res:6D980CE1:0005B105:A06346EA",
            ],
            ShaderModel::Invisible => unreachable!("the invisible model has no layer objects"),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct EffectSettings {
    /// `BlendingMode`; `None` keeps the model's alpha blend.
    pub blending: Option<&'static str>,
    pub soft_depth: Option<f32>,
    /// `UseFallOff` + start/stop angle, start/stop opacity.
    pub falloff: Option<[f32; 4]>,
    pub emissive_only: bool,
}

#[derive(Default)]
pub struct MatSettings {
    pub two_sided: bool,
    pub alpha_test: Option<f32>,
    pub emissive_scale: f32,
    /// BGSM `EmittanceColor`; white when absent.
    pub emissive_tint: Option<[f32; 3]>,
    pub shader_model: ShaderModel,
    pub effect: Option<EffectSettings>,
}

const SHADER_MODEL_IMPORT: &str = "Data\\MATERIALS\\Layered\\ShaderModels\\1LayerStandard.mat";

const LAYER_PARENT: &str = "res:F316D5F5:0005A4F1:A487E721";
const MATERIAL_PARENT: &str = "res:F316D64C:0005A4F1:A487E721";
const TEXTURESET_PARENT: &str = "res:F316D666:0005A4F1:A487E721";
const UVSTREAM_PARENT: &str = "res:20150940:0005A709:A487E721";

/// "FO4SF" as ASCII bytes reinterpreted big-endian-hex. Outside vanilla's 3rd `res:` component range
/// (`0xA0000000..0xA8000000`), so minted ids never collide with a base-game or Creation id.
const ID_MAGIC: &str = "F04F5346";

/// FO4's `EmittanceMult` is unitless; Starfield's `LuminousEmittance` is physical cd/m^2. FO4's default mult of 1.0
/// lands on 250 cd/m^2, vanilla's "bright glow" exemplar; tune this if emissive intensity reads wrong in game.
const EMISSIVE_CALIBRATION: f32 = 250.0;

fn object_id(crc: u32, slot: u8) -> String {
    format!("res:{crc:08X}:00F0000{slot}:{ID_MAGIC}")
}

fn material_name(mat_rel: &str) -> String {
    let file = mat_rel.rsplit(['/', '\\']).next().unwrap_or(mat_rel);
    if file.len() >= 4 && file[file.len() - 4..].eq_ignore_ascii_case(".mat") {
        file[..file.len() - 4].to_owned()
    } else {
        file.to_owned()
    }
}

/// Texture `FileName` values are `Data\`-prefixed and backslash-separated, unlike the NIF-side material path.
fn to_data_backslash_path(path: &str) -> String {
    let backslashed = path.replace('/', "\\");
    if backslashed.len() >= 5 && backslashed[..5].eq_ignore_ascii_case("data\\") {
        backslashed
    } else {
        format!("Data\\{backslashed}")
    }
}

/// Shortest decimal string that reads back as the same f32, in vanilla's mixed integer/decimal style (`"250"`, `"0.333333"`).
fn format_scalar(value: f32) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.6}")
    }
}

fn texture_slot(index: u8, path: &str) -> Value {
    json!({
        "Data": { "FileName": to_data_backslash_path(path) },
        "Index": index,
        "Type": "BSMaterial::MRTextureFile",
        "Version": 1
    })
}

/// `mat_rel` is the on-disk output path in the `mat_out_rel` convention (lowercase, forward slashes); it seeds the `res:`
/// id CRC and is lowercased into the NIF's `MaterialID` CRC. `seen_crcs` rejects id collisions across a writer session.
pub fn write_starfield_mat(
    mat_rel: &str,
    tex: &MatTextures,
    settings: &MatSettings,
    seen_crcs: &mut HashSet<u32>,
) -> Result<String, String> {
    let crc = bethesda_crc32(mat_rel.to_ascii_lowercase().as_bytes());
    if !seen_crcs.insert(crc) {
        return Err(format!(
            "CRC32 collision writing '{mat_rel}': id 0x{crc:08X} was already minted by \
             another material in this writer session (res: ids must be \
             unique)"
        ));
    }

    let layer_id = object_id(crc, 1);
    let material_id = object_id(crc, 2);
    let textureset_id = object_id(crc, 3);
    let uvstream_id = object_id(crc, 4);
    let name = material_name(mat_rel);
    if settings.shader_model == ShaderModel::Invisible {
        let import = ShaderModel::Invisible.import();
        let doc = json!({
            "Import": [import],
            "Objects": [{
                "Components": [{ "Data": { "Name": name }, "Index": 0, "Type": "BSComponentDB::CTName" }],
                "Parent": import
            }],
            "Version": 1
        });
        return serde_json::to_string_pretty(&doc).map_err(|err| err.to_string());
    }

    let mut root_components = vec![
        json!({ "Data": { "Name": name }, "Index": 0, "Type": "BSComponentDB::CTName" }),
        json!({ "Data": { "ID": layer_id }, "Index": 0, "Type": "BSMaterial::LayerID" }),
    ];
    let model = settings.shader_model;
    let [layer_parent, material_parent, textureset_parent, uvstream_parent] = model.parents();
    // The vegetation model is two-sided already; the decal model owns its alpha settings.
    if settings.two_sided && model != ShaderModel::Vegetation {
        // `BSMaterial::ParamBool` Index:0 on the root is TwoSided. Only 30/48,745 vanilla files set it directly; most pick the
        // TwoSided1Layer shader model. If this renders one-sided in game, switch `Import`/root `Parent` to
        // `Data\MATERIALS\Layered\ShaderModels\TwoSided1Layer.mat` and its own four sub-object ids instead of this flag.
        root_components.push(json!({
            "Data": { "Value": "true" },
            "Index": 0,
            "Type": "BSMaterial::ParamBool"
        }));
    }
    if model.is_effect() {
        let fx = settings.effect.clone().unwrap_or_default();
        let mut data = serde_json::Map::new();
        let mut put = |key: &str, value: String| {
            data.insert(key.to_owned(), Value::String(value));
        };
        if let Some(threshold) = settings.alpha_test {
            put("AlphaTestThreshold", format_scalar(threshold));
        }
        if let Some(mode) = fx.blending {
            put("BlendingMode", mode.to_owned());
        }
        if fx.emissive_only {
            put("EmissiveOnlyEffect", "true".to_owned());
        }
        if let Some(depth) = fx.soft_depth {
            put("SoftEffect", "true".to_owned());
            put("SoftFalloffDepth", format_scalar(depth));
        }
        if let Some([start_angle, stop_angle, start_opacity, stop_opacity]) = fx.falloff {
            put("UseFallOff", "true".to_owned());
            put("FalloffStartAngle", format_scalar(start_angle));
            put("FalloffStopAngle", format_scalar(stop_angle));
            put("FalloffStartOpacity", format_scalar(start_opacity));
            put("FalloffStopOpacity", format_scalar(stop_opacity));
        }
        root_components.push(json!({ "Data": data, "Index": 0, "Type": "BSMaterial::EffectSettingsComponent" }));
    }
    if let Some(threshold) = settings.alpha_test.filter(|_| model != ShaderModel::Decal && !model.is_effect()) {
        // HasOpacity is the master switch: setting only AlphaTestThreshold renders fully opaque,
        // so both are always emitted together.
        root_components.push(json!({
            "Data": {
                "AlphaTestThreshold": format_scalar(threshold),
                "HasOpacity": "true"
            },
            "Index": 0,
            "Type": "BSMaterial::AlphaSettingsComponent"
        }));
    }
    let tint = settings.emissive_tint.unwrap_or([1.0; 3]).map(format_scalar);
    let tint_color = json!({
        "Data": { "Value": { "Data": { "w": "1", "x": tint[0], "y": tint[1], "z": tint[2] }, "Type": "XMFLOAT4" } },
        "Type": "BSMaterial::Color",
        "Version": 1
    });
    if tex.emissive.is_some() && model.is_effect() {
        // Vanilla effect materials drive emission through the layered component, not EmissiveSettings.
        root_components.push(json!({
            "Data": {
                "Enabled": "true",
                "FirstLayerTint": tint_color,
                "LuminousEmittance": format_scalar(settings.emissive_scale)
            },
            "Index": 0,
            "Type": "BSMaterial::LayeredEmissivityComponent",
            "Version": 1
        }));
    } else if tex.emissive.is_some() {
        root_components.push(json!({
            "Data": {
                "Enabled": "true",
                "Settings": {
                    "Data": {
                        "EmissiveTint": tint_color,
                        "LuminousEmittance": format_scalar(settings.emissive_scale)
                    },
                    "Type": "BSMaterial::EmittanceSettings"
                }
            },
            "Index": 0,
            "Type": "BSMaterial::EmissiveSettingsComponent",
            "Version": 1
        }));
    }
    let root = json!({
        "Components": root_components,
        "Parent": model.import()
    });

    let layer = json!({
        "Components": [
            { "Data": { "Name": format!("{name}_Layer1") }, "Index": 0, "Type": "BSComponentDB::CTName" },
            { "Data": { "ID": material_id }, "Index": 0, "Type": "BSMaterial::MaterialID" },
            { "Data": { "ID": uvstream_id }, "Index": 0, "Type": "BSMaterial::UVStreamID" }
        ],
        "Edges": [ { "EdgeIndex": 0, "To": "<this>", "Type": "BSComponentDB2::OuterEdge" } ],
        "ID": layer_id,
        "Parent": layer_parent
    });

    let material = json!({
        "Components": [
            { "Data": { "Name": format!("{name}_Material1") }, "Index": 0, "Type": "BSComponentDB::CTName" },
            { "Data": { "ID": textureset_id }, "Index": 0, "Type": "BSMaterial::TextureSetID" }
        ],
        "Edges": [ { "EdgeIndex": 0, "To": layer_id, "Type": "BSComponentDB2::OuterEdge" } ],
        "ID": material_id,
        "Parent": material_parent
    });

    // Slots 0/3/4 unless empty (no FO4 `_d` to build them from); the rest when present. A
    // missing slot inherits the shader model's default (white AO).
    let mut ts_components = vec![json!({ "Data": { "Name": format!("{name}_TextureSet1") }, "Index": 0, "Type": "BSComponentDB::CTName" })];
    if !tex.color.is_empty() {
        ts_components.push(texture_slot(0, &tex.color));
    }
    if let Some(normal) = &tex.normal {
        ts_components.push(texture_slot(1, normal));
    }
    if let Some(opacity) = &tex.opacity {
        ts_components.push(texture_slot(2, opacity));
    }
    for (slot, path) in [(3, &tex.rough), (4, &tex.metal)] {
        if !path.is_empty() {
            ts_components.push(texture_slot(slot, path));
        }
    }
    if let Some(ao) = &tex.ao {
        ts_components.push(texture_slot(5, ao));
    }
    if let Some(height) = &tex.height {
        ts_components.push(texture_slot(6, height));
    }
    if let Some(emissive) = &tex.emissive {
        ts_components.push(texture_slot(7, emissive));
    }
    let textureset = json!({
        "Components": ts_components,
        "Edges": [ { "EdgeIndex": 0, "To": material_id, "Type": "BSComponentDB2::OuterEdge" } ],
        "ID": textureset_id,
        "Parent": textureset_parent
    });

    let uvstream = json!({
        "Components": [
            { "Data": { "Name": format!("{name}_UVStream1") }, "Index": 0, "Type": "BSComponentDB::CTName" }
        ],
        "Edges": [ { "EdgeIndex": 0, "To": layer_id, "Type": "BSComponentDB2::OuterEdge" } ],
        "ID": uvstream_id,
        "Parent": uvstream_parent
    });

    let doc = json!({
        "Import": [model.import()],
        "Objects": [root, layer, material, textureset, uvstream],
        "Version": 1
    });

    serde_json::to_string_pretty(&doc).map_err(|err| err.to_string())
}

fn split_ext(path: &str) -> (&str, &str) {
    let name_start = path.rfind(['/', '\\']).map_or(0, |pos| pos + 1);
    match path[name_start..].rfind('.') {
        Some(rel_pos) => path.split_at(name_start + rel_pos),
        None => (path, ""),
    }
}

fn strip_suffix_ci<'a>(stem: &'a str, suffix: &str) -> Option<&'a str> {
    if stem.len() > suffix.len() && stem[stem.len() - suffix.len()..].eq_ignore_ascii_case(suffix) {
        Some(&stem[..stem.len() - suffix.len()])
    } else {
        None
    }
}

fn family_base(path: &str, known_suffixes: &[&str]) -> String {
    let (stem, _ext) = split_ext(path);
    for suffix in known_suffixes {
        if let Some(base) = strip_suffix_ci(stem, suffix) {
            return base.to_owned();
        }
    }
    stem.to_owned()
}

pub fn bgsm_uses_opacity(data: &bgsm::BgsmData) -> bool {
    data.header.alpha_test || data.header.alpha_blend_mode0 != 0 || data.header.decal
}

/// Every slot is named `Textures/<diffuse dir>/<diffuse stem without _d>_<role>.dds`, where the `starfield_textures`
/// phase writes the set. Output paths carry no `Data\` prefix and use forward slashes (`mat_out_rel`). FO4 alpha
/// blending maps to alpha testing at the BGSM ref, since Starfield's lit standard models have no blended path.
pub fn map_bgsm_to_mat_inputs(bgsm_bytes: &[u8]) -> Result<(MatTextures, MatSettings), String> {
    let (data, bgem) = parse_fo4_material(bgsm_bytes)?;
    let present = |path: &str| !path.replace('\0', "").trim().is_empty();

    let diffuse = data.DiffuseTexture.replace('\0', "").trim().replace('\\', "/");
    let diffuse = diffuse.trim_start_matches('/');
    if diffuse.is_empty() {
        return Ok((MatTextures::default(), MatSettings { shader_model: ShaderModel::Invisible, ..Default::default() }));
    }
    let rel = match diffuse.get(..9) {
        Some(prefix) if prefix.eq_ignore_ascii_case("textures/") => &diffuse[9..],
        _ => diffuse,
    };
    let base = format!("Textures/{}", family_base(rel, &["_d"]));
    let slot = |role: &str| format!("{base}_{role}.dds");

    let model = match &bgem {
        Some(e) if e.GlassEnabled == Some(true) => ShaderModel::EffectGlass,
        Some(e) if e.EffectLightingEnabled => ShaderModel::Effect,
        Some(_) => ShaderModel::EffectEmissive,
        None => bgsm_shader_model(&data),
    };
    let opacity = bgsm_uses_opacity(&data);
    let color = match palette_suffix(&data) {
        Some(suffix) => slot(&format!("{suffix}_color")),
        None => slot("color"),
    };
    let glow = present(data.GlowTexture.as_deref().unwrap_or("")) && (data.EmitEnabled || data.Glowmap);
    let tex = MatTextures {
        // An unlit FO4 effect's colour is its emission (vanilla effects reuse `_color` in slot 7).
        emissive: if model == ShaderModel::EffectEmissive { Some(color.clone()) } else { glow.then(|| slot("emissive")) },
        color,
        normal: present(&data.NormalTexture).then(|| slot("normal")),
        rough: slot("rough"),
        metal: slot("metal"),
        // Normal-map AO needs tangent-space slopes; effects have no occlusion term.
        ao: (present(&data.NormalTexture) && !data.ModelSpaceNormals && !model.is_effect()).then(|| slot("ao")),
        opacity: opacity.then(|| slot("opacity")),
        height: present(data.DisplacementTexture.as_deref().unwrap_or("")).then(|| slot("height")),
    };

    let header = &data.header;
    let alpha_test = if model.is_effect() {
        header.alpha_test.then(|| f32::from(header.alpha_test_ref) / 255.0)
    } else {
        opacity.then(|| f32::from(header.alpha_test_ref) / 255.0)
    };
    let effect = bgem.as_ref().map(|e| EffectSettings {
        blending: effect_blending(header),
        soft_depth: e.SoftEnabled.then_some(e.SoftDepth),
        falloff: e.FalloffEnabled.then_some([e.FalloffStartAngle, e.FalloffStopAngle, e.FalloffStartOpacity, e.FalloffStopOpacity]),
        emissive_only: model == ShaderModel::EffectEmissive,
    });
    let settings = MatSettings {
        two_sided: header.two_sided,
        alpha_test,
        emissive_scale: data.EmittanceMult.clamp(0.0, 100.0) * EMISSIVE_CALIBRATION,
        emissive_tint: data.EmittanceColor,
        shader_model: model,
        effect: effect.or_else(|| model.is_effect().then(|| EffectSettings { blending: effect_blending(header), ..Default::default() })),
    };

    Ok((tex, settings))
}

/// The Starfield model an FO4 BGSM's own flags select; foliage is the caller's (class) choice.
fn bgsm_shader_model(data: &bgsm::BgsmData) -> ShaderModel {
    let h = &data.header;
    if h.decal {
        ShaderModel::Decal
    } else if h.refraction {
        ShaderModel::EffectGlass
    } else if data.Hair {
        ShaderModel::Hair
    } else if data.EnvironmentMappingEye == Some(true) {
        ShaderModel::Eye
    } else if data.SkinTint || data.Facegen {
        ShaderModel::BodySkin
    } else {
        ShaderModel::Standard
    }
}

/// FO4 blend factors (`D3D`-style enum: 0 One, 1 Zero, 4 DestColor, 6 SrcAlpha, 7 InvSrcAlpha):
/// a `One` destination adds, a `DestColor` source multiplies, everything else alpha blends.
fn effect_blending(h: &crate::base::BaseHeader) -> Option<&'static str> {
    match (h.alpha_blend_mode0 != 0, h.alpha_blend_mode1, h.alpha_blend_mode2) {
        (true, _, 0) => Some("Additive"),
        (true, 4, _) => Some("Multiply"),
        _ => None,
    }
}

/// Reads a BGSM or BGEM; a BGEM comes back with its BGSM-shaped view (base texture as diffuse,
/// base colour/scale as emittance) so the texture derivation treats both alike.
pub fn parse_fo4_material(bytes: &[u8]) -> Result<(bgsm::BgsmData, Option<crate::bgem::BgemData>), String> {
    if bytes.get(..4) == Some(&crate::bgem::BGEM_SIGNATURE.to_le_bytes()) {
        let e = crate::bgem::parse(bytes).map_err(|err| err.to_string())?;
        return Ok((bgem_as_bgsm(&e), Some(e)));
    }
    bgsm::parse(bytes).map(|d| (d, None)).map_err(|err| err.to_string())
}

fn bgem_as_bgsm(e: &crate::bgem::BgemData) -> bgsm::BgsmData {
    bgsm::BgsmData {
        header: e.header.clone(),
        DiffuseTexture: e.BaseTexture.clone(),
        NormalTexture: e.NormalTexture.clone(),
        GreyscaleTexture: e.GrayscaleTexture.clone(),
        GlowTexture: e.GlowTexture.clone(),
        EmitEnabled: e.Glowmap == Some(true),
        Glowmap: e.Glowmap == Some(true),
        EmittanceColor: Some(e.BaseColor),
        EmittanceMult: e.BaseColorScale,
        // shortcut: FO4 effects pick the palette row per particle/vertex; the middle row stands in.
        GrayscaleToPaletteScale: 0.5,
        Smoothness: 1.0,
        ..Default::default()
    }
}

/// `<palette stem>_p<row>` when FO4 recolours `_d` through a greyscale palette: Starfield has no
/// palette lookup, so the textures phase bakes `_color` per palette and row under this name.
pub fn palette_suffix(data: &bgsm::BgsmData) -> Option<String> {
    let grey = data.GreyscaleTexture.replace('\0', "").trim().replace('\\', "/");
    let name = grey.rsplit('/').next().unwrap_or("");
    if !data.header.grayscale_to_palette_color || name.is_empty() {
        return None;
    }
    let row = (data.GrayscaleToPaletteScale.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some(format!("{}_p{row}", split_ext(name).0.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base::BaseHeader;
    use crate::bgsm::BgsmData;

    fn opaque_textures() -> MatTextures {
        MatTextures {
            color: "textures/fo4sf/bldconcrete01_color.dds".to_owned(),
            normal: Some("textures/fo4sf/bldconcrete01_normal.dds".to_owned()),
            rough: "textures/fo4sf/bldconcrete01_rough.dds".to_owned(),
            metal: "textures/fo4sf/bldconcrete01_metal.dds".to_owned(),
            ao: None,
            emissive: None,
            opacity: None,
            height: None,
        }
    }

    fn opaque_settings() -> MatSettings {
        MatSettings {
            two_sided: false,
            alpha_test: None,
            emissive_scale: 0.0,
            ..Default::default()
        }
    }

    fn parent_constants() -> [&'static str; 4] {
        [
            LAYER_PARENT,
            MATERIAL_PARENT,
            TEXTURESET_PARENT,
            UVSTREAM_PARENT,
        ]
    }

    #[test]
    fn opaque_output_parses_and_matches_r5_5_3_structure() {
        let mut seen = HashSet::new();
        let text = write_starfield_mat(
            "materials/fo4sf/architecture/buildings/bldconcrete01.mat",
            &opaque_textures(),
            &opaque_settings(),
            &mut seen,
        )
        .expect("write succeeds");

        let doc: Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(doc["Version"], 1);
        assert_eq!(doc["Import"][0], SHADER_MODEL_IMPORT);

        let objects = doc["Objects"].as_array().expect("Objects array");
        assert_eq!(
            objects.len(),
            5,
            "root + Layer/Material/TextureSet/UVStream"
        );

        let roots: Vec<_> = objects.iter().filter(|o| o.get("ID").is_none()).collect();
        assert_eq!(roots.len(), 1, "exactly one root object without an ID");
        assert_eq!(roots[0]["Parent"], SHADER_MODEL_IMPORT);

        let sub_objects: Vec<_> = objects.iter().filter(|o| o.get("ID").is_some()).collect();
        assert_eq!(sub_objects.len(), 4);

        let mut ids = HashSet::new();
        let mut parents = HashSet::new();
        for object in &sub_objects {
            ids.insert(object["ID"].as_str().unwrap().to_owned());
            parents.insert(object["Parent"].as_str().unwrap().to_owned());
        }
        assert_eq!(ids.len(), 4, "four distinct object ids");

        let expected_parents: HashSet<String> =
            parent_constants().iter().map(|s| s.to_string()).collect();
        assert_eq!(
            parents, expected_parents,
            "exactly the four parent constants"
        );

        for object in objects {
            if let Some(edges) = object.get("Edges").and_then(Value::as_array) {
                for edge in edges {
                    let to = edge["To"].as_str().unwrap();
                    if to != "<this>" {
                        assert!(ids.contains(to), "dangling edge target {to}");
                    }
                }
            }
        }
    }

    #[test]
    fn scalars_inside_components_data_are_json_strings() {
        let mut seen = HashSet::new();
        let text = write_starfield_mat(
            "materials/fo4sf/scalars_probe.mat",
            &opaque_textures(),
            &MatSettings {
                two_sided: true,
                alpha_test: Some(0.333_333),
                emissive_scale: 250.0,
                ..Default::default()
            },
            &mut seen,
        )
        .expect("write succeeds");
        let doc: Value = serde_json::from_str(&text).expect("valid JSON");

        for object in doc["Objects"].as_array().unwrap() {
            for component in object["Components"].as_array().unwrap() {
                assert!(component["Index"].is_number(), "Index must be a number");
                if let Some(version) = component.get("Version") {
                    assert!(version.is_number(), "Version must be a number");
                }
            }
        }

        let root = doc["Objects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o.get("ID").is_none())
            .unwrap();
        let mut saw_alpha = false;
        let mut saw_two_sided = false;
        for component in root["Components"].as_array().unwrap() {
            if component["Type"] == "BSMaterial::AlphaSettingsComponent" {
                saw_alpha = true;
                assert!(component["Data"]["HasOpacity"].is_string());
                assert!(component["Data"]["AlphaTestThreshold"].is_string());
                assert_eq!(component["Data"]["AlphaTestThreshold"], "0.333333");
                assert_eq!(component["Data"]["HasOpacity"], "true");
            }
            if component["Type"] == "BSMaterial::ParamBool" {
                saw_two_sided = true;
                assert!(component["Data"]["Value"].is_string());
                assert_eq!(component["Data"]["Value"], "true");
            }
        }
        assert!(saw_alpha && saw_two_sided);
    }

    #[test]
    fn crc_collision_guard_trips() {
        let mut seen = HashSet::new();
        write_starfield_mat(
            "materials/fo4sf/dup.mat",
            &opaque_textures(),
            &opaque_settings(),
            &mut seen,
        )
        .expect("first write succeeds");

        let err = write_starfield_mat(
            "materials/fo4sf/dup.mat",
            &opaque_textures(),
            &opaque_settings(),
            &mut seen,
        )
        .expect_err("second write with the same path must fail loudly");
        assert!(err.contains("collision"), "{err}");
    }

    fn fixture_bgsm_bytes() -> Vec<u8> {
        let header = BaseHeader {
            signature: bgsm::BGSM_SIGNATURE,
            version: 20,
            tile_u: false,
            tile_v: false,
            u_offset: 0.0,
            v_offset: 0.0,
            u_scale: 1.0,
            v_scale: 1.0,
            alpha: 1.0,
            alpha_blend_mode0: 0,
            alpha_blend_mode1: 6,
            alpha_blend_mode2: 7,
            alpha_test_ref: 128,
            alpha_test: true,
            zbuffer_write: true,
            zbuffer_test: true,
            ssr: false,
            wet_ssr: false,
            decal: false,
            two_sided: true,
            decal_nofade: false,
            non_occluder: false,
            refraction: false,
            refraction_falloff: false,
            refraction_power: 0.0,
            env_mapping: None,
            env_mapping_mask_scale: None,
            depth_bias: Some(false),
            grayscale_to_palette_color: false,
            mask_writes: Some(0),
        };
        let data = BgsmData {
            header,
            DiffuseTexture: "foo_d.dds".to_owned(),
            NormalTexture: "foo_n.dds".to_owned(),
            SmoothSpecTexture: "foo_s.dds".to_owned(),
            GreyscaleTexture: String::new(),
            EnvmapTexture: None,
            GlowTexture: Some("foo_g.dds".to_owned()),
            InnerLayerTexture: None,
            WrinklesTexture: Some(String::new()),
            DisplacementTexture: None,
            SpecularTexture: Some(String::new()),
            LightingTexture: Some(String::new()),
            FlowTexture: Some(String::new()),
            DistanceFieldAlphaTexture: None,
            EnableEditorAlphaRef: false,
            RimLighting: None,
            RimPower: None,
            BackLightPower: None,
            SubsurfaceLighting: None,
            SubsurfaceLightingRolloff: None,
            Translucency: Some(false),
            TranslucencyThickObject: Some(false),
            TranslucencyMixAlbedoWithSubsurfaceColor: Some(false),
            TranslucencySubsurfaceColor: Some([1.0, 1.0, 1.0]),
            TranslucencyTransmissiveScale: Some(0.0),
            TranslucencyTurbulence: Some(0.0),
            SpecularEnabled: true,
            SpecularColor: [1.0, 1.0, 1.0],
            SpecularMult: 1.0,
            Smoothness: 0.5,
            FresnelPower: 5.0,
            WetnessControlSpecScale: 1.0,
            WetnessControlSpecPowerScale: 1.0,
            WetnessControlSpecMinvar: 0.0,
            WetnessControlEnvMapScale: None,
            WetnessControlFresnelPower: 1.0,
            WetnessControlMetalness: 0.0,
            PBR: Some(true),
            CustomPorosity: Some(false),
            PorosityValue: Some(0.0),
            RootMaterialPath: String::new(),
            AnisoLighting: false,
            EmitEnabled: true,
            EmittanceColor: Some([1.0, 1.0, 1.0]),
            EmittanceMult: 1.0,
            ModelSpaceNormals: false,
            ExternalEmittance: false,
            LumEmittance: Some(0.0),
            UseAdaptativeEmissive: None,
            AdaptativeEmissive_ExposureOffset: None,
            AdaptativeEmissive_FinalExposureMin: None,
            AdaptativeEmissive_FinalExposureMax: None,
            BackLighting: None,
            ReceiveShadows: true,
            HideSecret: false,
            CastShadows: true,
            DissolveFade: false,
            AssumeShadowmask: false,
            Glowmap: false,
            EnvironmentMappingWindow: None,
            EnvironmentMappingEye: None,
            Hair: false,
            HairTintColor: [1.0, 1.0, 1.0],
            Tree: false,
            Facegen: false,
            SkinTint: false,
            Tessellate: false,
            DisplacementTextureBias: None,
            DisplacementTextureScale: None,
            TessellationPnScale: None,
            TessellationBaseFactor: None,
            TessellationFadeDistance: None,
            GrayscaleToPaletteScale: 0.0,
            SkewSpecularAlpha: Some(false),
            Terrain: Some(false),
            UnkInt1: None,
            TerrainThresholdFalloff: None,
            TerrainTilingDistance: None,
            TerrainRotationAngle: None,
        };
        bgsm::write(&data)
    }

    #[test]
    fn map_bgsm_to_mat_inputs_derives_suffixes_and_flags() {
        let bytes = fixture_bgsm_bytes();
        let (tex, settings) = map_bgsm_to_mat_inputs(&bytes).expect("maps fixture BGSM");

        assert_eq!(tex.color, "Textures/foo_color.dds");
        assert_eq!(tex.normal.as_deref(), Some("Textures/foo_normal.dds"));
        assert_eq!(tex.rough, "Textures/foo_rough.dds");
        assert_eq!(tex.metal, "Textures/foo_metal.dds");
        assert_eq!(tex.emissive.as_deref(), Some("Textures/foo_emissive.dds"));
        assert_eq!(tex.ao.as_deref(), Some("Textures/foo_ao.dds"));
        assert_eq!(tex.opacity.as_deref(), Some("Textures/foo_opacity.dds"));

        assert!(settings.two_sided);
        let threshold = settings.alpha_test.expect("alpha test enabled in fixture");
        assert!((threshold - 128.0 / 255.0).abs() < 1e-6);
        assert!((settings.emissive_scale - 250.0).abs() < 1e-6);
        assert_eq!(settings.shader_model, ShaderModel::Standard);
        assert_eq!(settings.emissive_tint, Some([1.0, 1.0, 1.0]));
    }

    #[test]
    fn map_names_every_slot_under_the_diffuse_set_and_maps_variants() {
        let mut data = bgsm::parse(&fixture_bgsm_bytes()).unwrap();
        data.DiffuseTexture = "Textures\\Props\\Can_d.dds\0".into();
        data.NormalTexture = "Shared/Flat_n.dds".into();
        data.ModelSpaceNormals = true;
        data.header.alpha_test = false;
        data.header.decal = true;
        data.EmitEnabled = false;
        let (tex, settings) = map_bgsm_to_mat_inputs(&bgsm::write(&data)).unwrap();
        assert_eq!(tex.normal.as_deref(), Some("Textures/Props/Can_normal.dds"), "the textures phase writes _n under the diffuse set");
        assert!(tex.ao.is_none(), "model-space normals give no AO");
        assert!(tex.emissive.is_none(), "a glow map without EmitEnabled/Glowmap does not emit");
        assert_eq!(tex.opacity.as_deref(), Some("Textures/Props/Can_opacity.dds"), "decals read _d alpha");
        assert_eq!(settings.shader_model, ShaderModel::Decal);
    }

    #[test]
    fn shader_models_set_import_parents_and_skip_inherited_settings() {
        let mut tex = opaque_textures();
        tex.ao = Some("textures/fo4sf/bldconcrete01_ao.dds".into());
        tex.opacity = Some("textures/fo4sf/bldconcrete01_opacity.dds".into());
        let settings = MatSettings { two_sided: true, alpha_test: Some(0.5), shader_model: ShaderModel::Vegetation, ..Default::default() };
        let text = write_starfield_mat("materials/fo4sf/leaf.mat", &tex, &settings, &mut HashSet::new()).unwrap();
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["Import"][0], ShaderModel::Vegetation.import());
        let objects = doc["Objects"].as_array().unwrap();
        let root = objects.iter().find(|o| o.get("ID").is_none()).unwrap();
        assert_eq!(root["Parent"], ShaderModel::Vegetation.import());
        let types: Vec<&str> = root["Components"].as_array().unwrap().iter().map(|c| c["Type"].as_str().unwrap()).collect();
        assert!(!types.contains(&"BSMaterial::ParamBool"), "vegetation is two-sided by its model");
        assert!(types.contains(&"BSMaterial::AlphaSettingsComponent"));
        let parents: HashSet<&str> = objects.iter().filter_map(|o| o.get("ID").and(o["Parent"].as_str())).collect();
        assert_eq!(parents, ShaderModel::Vegetation.parents().into_iter().collect());
        let textureset = objects.iter().find(|o| o["Parent"] == ShaderModel::Vegetation.parents()[2]).unwrap();
        let slots: Vec<u64> = textureset["Components"].as_array().unwrap().iter().filter_map(|c| c.get("Data")?.get("FileName").and(c["Index"].as_u64())).collect();
        assert_eq!(slots, vec![0, 1, 2, 3, 4, 5]);

        let decal = MatSettings { alpha_test: Some(0.5), shader_model: ShaderModel::Decal, ..Default::default() };
        let text = write_starfield_mat("materials/fo4sf/decal.mat", &opaque_textures(), &decal, &mut HashSet::new()).unwrap();
        assert!(!text.contains("AlphaSettingsComponent"), "the decal model owns its alpha settings");
        assert!(text.contains("1LayerStandardDecal.mat"));
    }

    #[test]
    fn emissive_variant_includes_emittance_settings_and_slot_seven() {
        let mut seen = HashSet::new();
        let mut tex = opaque_textures();
        tex.emissive = Some("textures/fo4sf/neonsign01_emissive.dds".to_owned());
        let settings = MatSettings {
            two_sided: false,
            alpha_test: None,
            emissive_scale: 250.0,
            ..Default::default()
        };
        let text = write_starfield_mat(
            "materials/fo4sf/setdressing/signage/neonsign01.mat",
            &tex,
            &settings,
            &mut seen,
        )
        .expect("write succeeds");
        let doc: Value = serde_json::from_str(&text).unwrap();

        let root = doc["Objects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o.get("ID").is_none())
            .unwrap();
        let emissive_component = root["Components"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["Type"] == "BSMaterial::EmissiveSettingsComponent")
            .expect("EmissiveSettingsComponent present");
        assert_eq!(emissive_component["Data"]["Enabled"], "true");
        assert_eq!(
            emissive_component["Data"]["Settings"]["Data"]["LuminousEmittance"],
            "250"
        );

        let textureset = doc["Objects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["Parent"] == TEXTURESET_PARENT)
            .expect("TextureSet object present");
        let has_slot_seven = textureset["Components"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["Type"] == "BSMaterial::MRTextureFile" && c["Index"] == 7);
        assert!(has_slot_seven, "slot 7 emissive texture must be present");
    }

    struct ReadMat {
        import: String,
        root: Vec<Value>,
        parents: [String; 4],
        slots: std::collections::BTreeMap<u64, String>,
    }

    fn read_back(text: &str) -> ReadMat {
        let doc: Value = serde_json::from_str(text).expect("valid JSON");
        let objects = doc["Objects"].as_array().unwrap();
        let by_id = |id: &str| objects.iter().find(|o| o["ID"] == id).unwrap_or_else(|| panic!("dangling id {id}"));
        let component = |o: &Value, ty: &str| o["Components"].as_array().unwrap().iter().find(|c| c["Type"] == ty).cloned().unwrap();
        let root = objects.iter().find(|o| o.get("ID").is_none()).unwrap();
        let layer = by_id(component(root, "BSMaterial::LayerID")["Data"]["ID"].as_str().unwrap());
        let material = by_id(component(layer, "BSMaterial::MaterialID")["Data"]["ID"].as_str().unwrap());
        let uv = by_id(component(layer, "BSMaterial::UVStreamID")["Data"]["ID"].as_str().unwrap());
        let textureset = by_id(component(material, "BSMaterial::TextureSetID")["Data"]["ID"].as_str().unwrap());
        let slots = textureset["Components"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["Type"] == "BSMaterial::MRTextureFile")
            .map(|c| (c["Index"].as_u64().unwrap(), c["Data"]["FileName"].as_str().unwrap().to_owned()))
            .collect();
        let parent = |o: &Value| o["Parent"].as_str().unwrap().to_owned();
        assert_eq!(doc["Import"][0], root["Parent"]);
        ReadMat {
            import: parent(root),
            root: root["Components"].as_array().unwrap().clone(),
            parents: [parent(layer), parent(material), parent(textureset), parent(uv)],
            slots,
        }
    }

    impl ReadMat {
        fn comp(&self, ty: &str) -> Option<&Value> {
            self.root.iter().find(|c| c["Type"] == format!("BSMaterial::{ty}"))
        }
    }

    fn roundtrip(bytes: &[u8]) -> (MatSettings, ReadMat) {
        let (tex, settings) = map_bgsm_to_mat_inputs(bytes).unwrap();
        let text = write_starfield_mat("materials/fo4sf/variant.mat", &tex, &settings, &mut HashSet::new()).unwrap();
        let read = read_back(&text);
        assert_eq!(read.import, settings.shader_model.import());
        assert_eq!(read.parents, settings.shader_model.parents().map(str::to_owned));
        (settings, read)
    }

    fn bgem_bytes(mutate: impl FnOnce(&mut crate::bgem::BgemData)) -> Vec<u8> {
        let mut e = crate::bgem::BgemData::default();
        e.header.signature = crate::bgem::BGEM_SIGNATURE;
        e.header.version = 2;
        e.header.alpha_blend_mode0 = 1;
        e.header.alpha_blend_mode1 = 6;
        e.header.alpha_blend_mode2 = 7;
        e.BaseTexture = "Effects/Smoke01_d.dds".into();
        e.BaseColor = [1.0, 0.5, 0.25];
        e.BaseColorScale = 2.0;
        mutate(&mut e);
        crate::bgem::write(&e)
    }

    #[test]
    fn unlit_bgem_is_an_emissive_only_effect_with_its_colour_as_emission() {
        let bytes = bgem_bytes(|e| {
            e.header.alpha_blend_mode2 = 0;
            e.SoftEnabled = true;
            e.SoftDepth = 50.0;
            e.FalloffEnabled = true;
            e.FalloffStartAngle = 1.0;
            e.FalloffStopAngle = 0.5;
            e.FalloffStartOpacity = 1.0;
            e.FalloffStopOpacity = 0.0;
        });
        let (settings, read) = roundtrip(&bytes);
        assert_eq!(settings.shader_model, ShaderModel::EffectEmissive);
        assert_eq!(read.slots.get(&0), read.slots.get(&7), "slot 7 reuses _color");
        assert_eq!(read.slots[&2], "Data\\Textures\\Effects\\Smoke01_opacity.dds", "blended effects read _d alpha");
        assert!(!read.slots.contains_key(&1) && !read.slots.contains_key(&5), "no normal map, no AO on effects");
        let fx = &read.comp("EffectSettingsComponent").unwrap()["Data"];
        assert_eq!(fx["BlendingMode"], "Additive");
        assert_eq!(fx["EmissiveOnlyEffect"], "true");
        assert_eq!((&fx["SoftEffect"], &fx["SoftFalloffDepth"]), (&Value::from("true"), &Value::from("50")));
        assert_eq!((&fx["UseFallOff"], &fx["FalloffStopAngle"]), (&Value::from("true"), &Value::from("0.500000")));
        let emissive = &read.comp("LayeredEmissivityComponent").unwrap()["Data"];
        assert_eq!(emissive["LuminousEmittance"], "500", "BaseColorScale x calibration");
        assert_eq!(emissive["FirstLayerTint"]["Data"]["Value"]["Data"]["y"], "0.500000", "BaseColor tints the emission");
        assert!(read.comp("EmissiveSettingsComponent").is_none() && read.comp("AlphaSettingsComponent").is_none());
    }

    #[test]
    fn bgsm_character_glass_parallax_and_palette_variants() {
        let base = bgsm::parse(&fixture_bgsm_bytes()).unwrap();
        let model = |mutate: &dyn Fn(&mut BgsmData)| {
            let mut data = base.clone();
            data.header.version = 2; // FO4 retail: eye/window flags and the displacement slot are pre-v7
            data.header.alpha_test = false;
            mutate(&mut data);
            roundtrip(&bgsm::write(&data))
        };
        assert_eq!(model(&|d| d.Hair = true).0.shader_model, ShaderModel::Hair);
        assert_eq!(model(&|d| d.EnvironmentMappingEye = Some(true)).0.shader_model, ShaderModel::Eye);
        assert_eq!(model(&|d| d.SkinTint = true).0.shader_model, ShaderModel::BodySkin);
        assert_eq!(model(&|d| d.Facegen = true).0.shader_model, ShaderModel::BodySkin);
        let (glass, read) = model(&|d| d.header.refraction = true);
        assert_eq!(glass.shader_model, ShaderModel::EffectGlass);
        assert!(read.comp("EffectSettingsComponent").is_some() && read.comp("LayeredEmissivityComponent").is_some(), "glow rides the effect emissivity");

        let (_, read) = model(&|d| d.DisplacementTexture = Some("foo_p.dds".into()));
        assert_eq!(read.slots[&6], "Data\\Textures\\foo_height.dds");

        let (_, read) = model(&|d| {
            d.header.grayscale_to_palette_color = true;
            d.GreyscaleTexture = "Actors/Palettes/HairPalette_grad.dds".into();
            d.GrayscaleToPaletteScale = 0.25;
        });
        assert_eq!(read.slots[&0], "Data\\Textures\\foo_hairpalette_grad_p64_color.dds", "palette baked per palette and row");
        let (_, read) = model(&|d| d.GreyscaleTexture = "Actors/Palettes/HairPalette_grad.dds".into());
        assert_eq!(read.slots[&0], "Data\\Textures\\foo_color.dds", "a palette without the flag is not applied");

        let mut blank = base.clone();
        blank.header.decal = true;
        blank.DiffuseTexture = String::new();
        let (tex, settings) = map_bgsm_to_mat_inputs(&bgsm::write(&blank)).unwrap();
        assert_eq!(settings.shader_model, ShaderModel::Invisible, "a blank decal converts to the invisible model");
        let doc: Value = serde_json::from_str(&write_starfield_mat("materials/fo4sf/blank.mat", &tex, &settings, &mut HashSet::new()).unwrap()).unwrap();
        assert_eq!(doc["Objects"].as_array().unwrap().len(), 1);
        assert_eq!(doc["Objects"][0]["Parent"], ShaderModel::Invisible.import());
    }

}
