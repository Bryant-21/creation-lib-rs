//! Per-game configuration table. Order of `PROFILES` is the registration order
//! and decides `detect_game` ties.

use serde_json::{Map, Value, json};

/// Game units per Havok unit for Skyrim/FO4-era engines.
pub const MODERN_HAVOK_SCALE: f64 = 69.99125;
/// Gamebryo-era games (Oblivion, FO3, FNV) use a tenth of the modern scale.
pub const LEGACY_HAVOK_SCALE: f64 = MODERN_HAVOK_SCALE / 10.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RemixProfile {
    pub ao_multiplier: f64,
    pub specular_multiplier: f64,
    pub gloss_multiplier: f64,
    pub spec_offset: f64,
    pub role_formats: &'static [(&'static str, &'static str)],
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GameProfile {
    pub id: &'static str,
    pub display_name: &'static str,
    pub bs_version_range: (i64, i64),
    pub nif_version: (i64, i64, i64, i64),
    pub user_version: i64,
    pub texture_slot_map: &'static [(&'static str, i64)],
    pub texture_suffixes: &'static [(&'static str, &'static str)],
    pub material_format: &'static str,
    pub material_model: &'static str,
    pub normal_has_blue_channel: bool,
    pub shader_modules: &'static [&'static str],
    pub effect_shader_modules: &'static [&'static str],
    pub havok_scale: Option<f64>,
    pub havok_version: Option<&'static str>,
    pub collision_layer_enum: &'static str,
    pub physics_material_enum: &'static str,
    pub archive_format: &'static str,
    pub archive_extensions: &'static [&'static str],
    pub env_var_name: &'static str,
    pub default_texture_prefix: &'static str,
    pub default_cubemap_path: &'static str,
    pub default_lighting_preset: &'static str,
    pub default_lighting_tuning: &'static str,
    pub papyrus_compiler_dir: Option<&'static str>,
    pub papyrus_flags: Option<&'static str>,
    pub papyrus_source_subpath: Option<&'static str>,
    pub havok_version_id: Option<i64>,
    pub has_havok_behaviors: bool,
    pub engine: &'static str,
    pub master_esm: Option<&'static str>,
    pub executable_name: Option<&'static str>,
    pub steam_app_id: Option<u32>,
    /// Other Steam store ids that ship the same game (regional or older editions).
    pub extra_steam_app_ids: &'static [u32],
    pub is_moddable: bool,
    pub wiki_dir: Option<&'static str>,
    pub texture_remix: Option<RemixProfile>,
    pub bgsm_version: i64,
    pub bgem_version: i64,
    pub asset_prefix: &'static str,
    pub voice_official_masters: &'static [&'static str],
    pub voice_container: &'static str,
    pub voice_lip: Option<&'static str>,
    pub data_subpath: &'static str,
    pub unreal_content_subpath: Option<&'static str>,
    pub unreal_version: Option<&'static str>,
    pub steam_api_subpath: Option<&'static str>,
}

const SPEC_GLOSS_SLOTS: &[(&str, i64)] = &[
    ("diffuse", 0),
    ("normal", 1),
    ("glow", 2),
    ("greyscale", 3),
    ("cubemap", 4),
    ("envmask", 5),
    ("subsurface", 6),
    ("specular", 7),
];
const SPEC_GLOSS_SUFFIXES: &[(&str, &str)] = &[
    ("diffuse", "_d"),
    ("normal", "_n"),
    ("glow", "_g"),
    ("specular", "_s"),
    ("subsurface", "_sk"),
];
const SPEC_GLOSS_SHADERS: &[&str] = &[
    "common",
    "lighting",
    "normal_decode",
    "fresnel",
    "tonemapping",
    "cubemap",
    "specgloss",
];
const LEGACY_SLOTS: &[(&str, i64)] = &[("diffuse", 0), ("normal", 1), ("glow", 2), ("greyscale", 3)];
const LEGACY_SUFFIXES: &[(&str, &str)] = &[("diffuse", "_d"), ("normal", "_n")];
const LEGACY_SHADERS: &[&str] = &["common", "lighting", "normal_decode", "specgloss"];
const EFFECT_SHADERS: &[&str] = &["common", "effect_emissive"];
const FO76_REMIX: RemixProfile = RemixProfile {
    ao_multiplier: 0.5,
    specular_multiplier: 1.0,
    gloss_multiplier: 1.0,
    spec_offset: 0.8,
    role_formats: &[
        ("d", "BC7_UNORM_SRGB"),
        ("n", "BC5_UNORM"),
        ("r", "BC7_UNORM"),
        ("l", "BC4_UNORM"),
        ("e", "BC7_UNORM_SRGB"),
        ("m", "BC4_UNORM"),
        ("g", "BC7_UNORM_SRGB"),
        ("s", "BC7_UNORM"),
    ],
};

const BASE: GameProfile = GameProfile {
    id: "",
    display_name: "",
    bs_version_range: (0, 0),
    nif_version: (20, 2, 0, 7),
    user_version: 12,
    texture_slot_map: SPEC_GLOSS_SLOTS,
    texture_suffixes: SPEC_GLOSS_SUFFIXES,
    material_format: "bgsm",
    material_model: "spec-gloss",
    normal_has_blue_channel: false,
    shader_modules: SPEC_GLOSS_SHADERS,
    effect_shader_modules: EFFECT_SHADERS,
    havok_scale: Some(MODERN_HAVOK_SCALE),
    havok_version: None,
    collision_layer_enum: "",
    physics_material_enum: "",
    archive_format: "ba2",
    archive_extensions: &[".ba2"],
    env_var_name: "",
    default_texture_prefix: "Textures/",
    default_cubemap_path: "Textures/Shared/Cubemaps/",
    default_lighting_preset: "studio",
    default_lighting_tuning: "",
    papyrus_compiler_dir: None,
    papyrus_flags: None,
    papyrus_source_subpath: None,
    havok_version_id: None,
    has_havok_behaviors: false,
    engine: "creation1",
    master_esm: None,
    executable_name: None,
    steam_app_id: None,
    extra_steam_app_ids: &[],
    is_moddable: true,
    wiki_dir: None,
    texture_remix: None,
    bgsm_version: 2,
    bgem_version: 2,
    asset_prefix: "",
    voice_official_masters: &[],
    voice_container: "wav",
    voice_lip: None,
    data_subpath: "Data",
    unreal_content_subpath: None,
    unreal_version: None,
    steam_api_subpath: None,
};

pub const FO4: GameProfile = GameProfile {
    id: "fo4",
    display_name: "Fallout 4",
    bs_version_range: (130, 139),
    collision_layer_enum: "Fallout4Layer",
    physics_material_enum: "Fallout4HavokMaterial",
    env_var_name: "FO4_EXTRACTED_DIR",
    default_lighting_tuning: "Fallout 4",
    papyrus_compiler_dir: Some("Papyrus Compiler"),
    papyrus_flags: Some("Institute_Papyrus_Flags.flg"),
    papyrus_source_subpath: Some("Data/Scripts/Source"),
    havok_version_id: Some(53),
    has_havok_behaviors: true,
    master_esm: Some("Fallout4.esm"),
    executable_name: Some("Fallout4.exe"),
    steam_app_id: Some(377160),
    wiki_dir: Some("fo4_wiki"),
    voice_official_masters: &[
        "Fallout4.esm",
        "DLCRobot.esm",
        "DLCworkshop01.esm",
        "DLCCoast.esm",
        "DLCworkshop02.esm",
        "DLCworkshop03.esm",
        "DLCNukaWorld.esm",
    ],
    voice_container: "fuz",
    voice_lip: Some("embedded"),
    ..BASE
};

pub const SKYRIMSE: GameProfile = GameProfile {
    id: "skyrimse",
    display_name: "Skyrim Special Edition",
    bs_version_range: (100, 109),
    collision_layer_enum: "SkyrimLayer",
    physics_material_enum: "SkyrimHavokMaterial",
    archive_format: "bsa",
    archive_extensions: &[".bsa"],
    env_var_name: "SKYRIMSE_EXTRACTED_DIR",
    default_cubemap_path: "Textures/Cubemaps/",
    default_lighting_tuning: "Skyrim SE",
    papyrus_compiler_dir: Some("Papyrus Compiler"),
    papyrus_flags: Some("TESV_Papyrus_Flags.flg"),
    papyrus_source_subpath: Some("Data/Source/Scripts"),
    havok_version_id: Some(46),
    master_esm: Some("Skyrim.esm"),
    executable_name: Some("SkyrimSE.exe"),
    steam_app_id: Some(489830),
    wiki_dir: Some("skyrim_wiki"),
    voice_official_masters: &[
        "Skyrim.esm",
        "Update.esm",
        "Dawnguard.esm",
        "HearthFires.esm",
        "Dragonborn.esm",
        "ccBGSSSE001-Fish.esm",
        "ccBGSSSE025-AdvDSGS.esm",
    ],
    voice_container: "fuz",
    voice_lip: Some("embedded"),
    ..BASE
};

pub const FO76: GameProfile = GameProfile {
    id: "fo76",
    display_name: "Fallout 76",
    bs_version_range: (150, 159),
    texture_slot_map: &[
        ("diffuse", 0),
        ("normal", 1),
        ("glow", 2),
        ("greyscale", 3),
        ("cubemap", 4),
        ("envmask", 5),
        ("subsurface", 6),
        ("specular", 7),
        ("reflectivity", 8),
        ("lighting", 9),
    ],
    texture_suffixes: &[
        ("diffuse", "_d"),
        ("normal", "_n"),
        ("glow", "_g"),
        ("lighting", "_l"),
        ("reflectivity", "_r"),
    ],
    material_model: "metallic-roughness",
    normal_has_blue_channel: true,
    shader_modules: &[
        "common",
        "lighting",
        "normal_decode",
        "fresnel",
        "tonemapping",
        "cubemap",
        "metalrough",
    ],
    collision_layer_enum: "Fallout76Layer",
    physics_material_enum: "Fallout76HavokMaterial",
    env_var_name: "FO76_EXTRACTED_DIR",
    default_lighting_tuning: "Fallout 76",
    havok_version_id: Some(56),
    has_havok_behaviors: true,
    master_esm: Some("SeventySix.esm"),
    executable_name: Some("Fallout76.exe"),
    steam_app_id: Some(1151340),
    is_moddable: false,
    texture_remix: Some(FO76_REMIX),
    bgsm_version: 20,
    bgem_version: 20,
    ..BASE
};

pub const STARFIELD: GameProfile = GameProfile {
    id: "starfield",
    display_name: "Starfield",
    bs_version_range: (170, 179),
    // Keyed by source suffix, not role name: the remix dispatches on file suffix directly.
    texture_slot_map: &[
        ("_color", 0),
        ("_normal", 1),
        ("_rough", 7),
        ("_metal", 7),
        ("_ao", 0),
        ("_emissive", 2),
    ],
    texture_suffixes: &[
        ("diffuse", "_color"),
        ("normal", "_normal"),
        ("roughness", "_rough"),
        ("metallic", "_metal"),
        ("ao", "_ao"),
        ("glow", "_emissive"),
    ],
    material_format: "mat",
    material_model: "metallic-roughness",
    normal_has_blue_channel: true,
    shader_modules: &[
        "common",
        "lighting",
        "normal_decode",
        "fresnel",
        "tonemapping",
        "cubemap",
        "starfield_layered",
    ],
    // Tagged format (Havok 2019+): vertices already in NIF-space.
    havok_scale: Some(1.0),
    // nif.xml has no Starfield-only enums: its Fallout 76 enums carry the STF version tag and
    // Starfield keys materials by the same name CRCs.
    collision_layer_enum: "Fallout76Layer",
    physics_material_enum: "Fallout76HavokMaterial",
    env_var_name: "STARFIELD_EXTRACTED_DIR",
    default_cubemap_path: "Textures/Cubemaps/",
    default_lighting_tuning: "Starfield",
    papyrus_compiler_dir: Some("Tools/Papyrus Compiler"),
    papyrus_flags: Some("Starfield_Papyrus_Flags.flg"),
    papyrus_source_subpath: Some("Data/Scripts/Source"),
    has_havok_behaviors: true,
    engine: "creation2",
    master_esm: Some("Starfield.esm"),
    executable_name: Some("Starfield.exe"),
    steam_app_id: Some(1716740),
    // Starfield CDB materials are the same CE2Material shape FO76 uses, so FO76's
    // PBR->spec-gloss tuning and BC-format table are reused until Starfield render data says otherwise.
    texture_remix: Some(FO76_REMIX),
    voice_official_masters: &[
        "Starfield.esm",
        "BlueprintShips-Starfield.esm",
        "OldMars.esm",
        "SFBGS003.esm",
        "SFBGS004.esm",
        "SFBGS006.esm",
        "SFBGS007.esm",
        "SFBGS008.esm",
        "SFBGS00D.esm",
        "SFBGS047.esm",
    ],
    ..BASE
};

pub const OBLIVION: GameProfile = GameProfile {
    id: "oblivion",
    display_name: "Oblivion",
    bs_version_range: (10, 10),
    nif_version: (20, 0, 0, 5),
    user_version: 11,
    texture_slot_map: LEGACY_SLOTS,
    texture_suffixes: LEGACY_SUFFIXES,
    shader_modules: LEGACY_SHADERS,
    havok_scale: Some(LEGACY_HAVOK_SCALE),
    collision_layer_enum: "OblivionLayer",
    physics_material_enum: "OblivionHavokMaterial",
    archive_format: "bsa",
    archive_extensions: &[".bsa"],
    env_var_name: "OBLIVION_EXTRACTED_DIR",
    default_cubemap_path: "Textures/",
    default_lighting_tuning: "Oblivion",
    engine: "gamebryo",
    master_esm: Some("Oblivion.esm"),
    executable_name: Some("Oblivion.exe"),
    steam_app_id: Some(22330),
    ..BASE
};

pub const OBLIVION_REMASTERED: GameProfile = GameProfile {
    id: "oblivionremastered",
    display_name: "Oblivion Remastered",
    executable_name: Some("OblivionRemastered.exe"),
    steam_app_id: Some(2623190),
    env_var_name: "OBLIVION_REMASTERED_EXTRACTED_DIR",
    engine: "bethesda_unreal",
    data_subpath: "OblivionRemastered/Content/Dev/ObvData/Data",
    unreal_content_subpath: Some("OblivionRemastered/Content"),
    unreal_version: Some("GAME_UE5_3"),
    steam_api_subpath: Some("Engine/Binaries/ThirdParty/Steamworks/Steamv153/Win64/steam_api64.dll"),
    ..OBLIVION
};

pub const FO3: GameProfile = GameProfile {
    id: "fo3",
    display_name: "Fallout 3",
    bs_version_range: (11, 11),
    user_version: 11,
    texture_slot_map: LEGACY_SLOTS,
    texture_suffixes: LEGACY_SUFFIXES,
    shader_modules: LEGACY_SHADERS,
    havok_scale: Some(LEGACY_HAVOK_SCALE),
    collision_layer_enum: "Fallout3Layer",
    physics_material_enum: "Fallout3HavokMaterial",
    archive_format: "bsa",
    archive_extensions: &[".bsa"],
    env_var_name: "FO3_EXTRACTED_DIR",
    default_cubemap_path: "Textures/",
    default_lighting_tuning: "Fallout 3",
    engine: "gamebryo",
    master_esm: Some("Fallout3.esm"),
    executable_name: Some("Fallout3.exe"),
    steam_app_id: Some(22370),
    // Original (non-GOTY) Fallout 3.
    extra_steam_app_ids: &[22300],
    wiki_dir: Some("fo3_nv_wiki"),
    voice_official_masters: &[
        "Fallout3.esm",
        "Anchorage.esm",
        "ThePitt.esm",
        "BrokenSteel.esm",
        "PointLookout.esm",
        "Zeta.esm",
    ],
    voice_container: "ogg",
    voice_lip: Some("sidecar"),
    ..BASE
};

pub const FNV: GameProfile = GameProfile {
    id: "fnv",
    display_name: "Fallout: New Vegas",
    bs_version_range: (34, 34),
    user_version: 11,
    texture_slot_map: LEGACY_SLOTS,
    texture_suffixes: LEGACY_SUFFIXES,
    shader_modules: LEGACY_SHADERS,
    havok_scale: Some(LEGACY_HAVOK_SCALE),
    // New Vegas shares Fallout 3's NIF versions, so nif.xml gives it Fallout 3's enums.
    collision_layer_enum: "Fallout3Layer",
    physics_material_enum: "Fallout3HavokMaterial",
    archive_format: "bsa",
    archive_extensions: &[".bsa"],
    env_var_name: "FONV_EXTRACTED_DIR",
    default_cubemap_path: "Textures/",
    default_lighting_tuning: "Fallout: New Vegas",
    engine: "gamebryo",
    master_esm: Some("FalloutNV.esm"),
    executable_name: Some("FalloutNV.exe"),
    steam_app_id: Some(22380),
    // New Vegas PCR (Polish/Czech/Russian release).
    extra_steam_app_ids: &[22490],
    wiki_dir: Some("fo3_nv_wiki"),
    voice_official_masters: &[
        "FalloutNV.esm",
        "DeadMoney.esm",
        "HonestHearts.esm",
        "OldWorldBlues.esm",
        "LonesomeRoad.esm",
        "GunRunnersArsenal.esm",
        "ClassicPack.esm",
        "MercenaryPack.esm",
        "TribalPack.esm",
        "CaravanPack.esm",
    ],
    voice_container: "ogg",
    voice_lip: Some("sidecar"),
    ..BASE
};

pub const PROFILES: &[GameProfile] = &[FO4, SKYRIMSE, FO76, STARFIELD, OBLIVION, FO3, FNV, OBLIVION_REMASTERED];

pub fn data_dir(game_id: &str, root: &std::path::Path) -> std::path::PathBuf {
    if root.file_name().is_some_and(|name| name.eq_ignore_ascii_case("Data")) {
        root.to_path_buf()
    } else {
        root.join(get_profile(game_id).map_or("Data", |profile| profile.data_subpath))
    }
}

pub fn get_profile(game_id: &str) -> Option<&'static GameProfile> {
    PROFILES.iter().find(|p| p.id == game_id)
}

/// First registered profile whose BS version range contains `bs_version`.
pub fn detect_game(bs_version: i64) -> Option<&'static GameProfile> {
    PROFILES
        .iter()
        .find(|p| p.bs_version_range.0 <= bs_version && bs_version <= p.bs_version_range.1)
}

fn opt<T: Into<Value>>(value: Option<T>) -> Value {
    value.map_or(Value::Null, Into::into)
}

fn pair_map<V: Into<Value> + Copy>(entries: &[(&str, V)]) -> Value {
    Value::Object(
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), (*v).into()))
            .collect::<Map<_, _>>(),
    )
}

impl RemixProfile {
    pub fn to_json(&self) -> Value {
        json!({
            "ao_multiplier": self.ao_multiplier,
            "specular_multiplier": self.specular_multiplier,
            "gloss_multiplier": self.gloss_multiplier,
            "spec_offset": self.spec_offset,
            "role_formats": self.role_formats.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
        })
    }
}

impl GameProfile {
    /// Dump shaped like `dataclasses.asdict` of a profile (tuples as arrays).
    pub fn to_json(&self) -> Value {
        let (a, b, c, d) = self.nif_version;
        json!({
            "id": self.id,
            "display_name": self.display_name,
            "bs_version_range": [self.bs_version_range.0, self.bs_version_range.1],
            "nif_version": [a, b, c, d],
            "user_version": self.user_version,
            "texture_slot_map": pair_map(self.texture_slot_map),
            "texture_suffixes": pair_map(self.texture_suffixes),
            "material_format": self.material_format,
            "material_model": self.material_model,
            "normal_has_blue_channel": self.normal_has_blue_channel,
            "shader_modules": self.shader_modules,
            "effect_shader_modules": self.effect_shader_modules,
            "havok_scale": opt(self.havok_scale),
            "havok_version": opt(self.havok_version),
            "collision_layer_enum": self.collision_layer_enum,
            "physics_material_enum": self.physics_material_enum,
            "archive_format": self.archive_format,
            "archive_extensions": self.archive_extensions,
            "env_var_name": self.env_var_name,
            "default_texture_prefix": self.default_texture_prefix,
            "default_cubemap_path": self.default_cubemap_path,
            "default_lighting_preset": self.default_lighting_preset,
            "default_lighting_tuning": self.default_lighting_tuning,
            "papyrus_compiler_dir": opt(self.papyrus_compiler_dir),
            "papyrus_flags": opt(self.papyrus_flags),
            "papyrus_source_subpath": opt(self.papyrus_source_subpath),
            "havok_version_id": opt(self.havok_version_id),
            "has_havok_behaviors": self.has_havok_behaviors,
            "engine": self.engine,
            "master_esm": opt(self.master_esm),
            "executable_name": opt(self.executable_name),
            "steam_app_id": opt(self.steam_app_id),
            "is_moddable": self.is_moddable,
            "wiki_dir": opt(self.wiki_dir),
            "texture_remix": self.texture_remix.map_or(Value::Null, |r| r.to_json()),
            "bgsm_version": self.bgsm_version,
            "bgem_version": self.bgem_version,
            "asset_prefix": self.asset_prefix,
            "voice_official_masters": self.voice_official_masters,
            "voice_container": self.voice_container,
            "voice_lip": opt(self.voice_lip),
        })
    }
}

/// All profiles keyed by id, in registration order.
pub fn profiles_json() -> Value {
    Value::Object(PROFILES.iter().map(|p| (p.id.to_string(), p.to_json())).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUPPORTED: [&str; 5] = ["fo4", "skyrimse", "fnv", "fo3", "starfield"];

    fn expected(game: &str) -> (&'static str, Option<&'static str>) {
        match game {
            "fo4" | "skyrimse" => ("fuz", Some("embedded")),
            "fnv" | "fo3" => ("ogg", Some("sidecar")),
            _ => ("wav", None),
        }
    }

    #[test]
    fn voice_fields_and_invariants() {
        for game in SUPPORTED {
            let p = get_profile(game).unwrap();
            assert_eq!((p.voice_container, p.voice_lip), expected(game), "{game}");
            let masters = p.voice_official_masters;
            assert!(!masters.is_empty(), "{game} must pin at least one master");
            assert!(masters.iter().all(|m| m.to_lowercase().ends_with(".esm")));
            let mut unique: Vec<_> = masters.to_vec();
            unique.sort();
            unique.dedup();
            assert_eq!(unique.len(), masters.len(), "duplicate master");
            if p.voice_container == "wav" {
                assert!(p.voice_lip.is_none());
            }
            if p.voice_lip == Some("embedded") {
                assert_eq!(p.voice_container, "fuz");
            }
        }
    }

    #[test]
    fn profile_table_matches_baseline() {
        let Some(dir) = std::env::var_os("MK_PARITY_DIR") else { return };
        let path = std::path::Path::new(&dir).join("c1").join("game_profiles.json");
        let baseline: Value = serde_json::from_slice(&source_vfs::read(path).unwrap()).unwrap();
        let ours = profiles_json();
        for (id, theirs) in baseline.as_object().unwrap() {
            assert_eq!(&ours[id.as_str()], theirs, "profile {id}");
        }
    }
}
