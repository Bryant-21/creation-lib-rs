use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Format {
    Bc1,
    Bc2,
    Bc3,
    Bc5,
    Bc7,
    Rgba8,
    Bgr565,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum OptimizeUnseen {
    Off,
    On,
    Depth(f32),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TerrainSource {
    #[default]
    Land,
    Btd,
    Btd4,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ObjectSource {
    Records,
    Fo76Bto,
    Fo76BtoAtlas,
    Fo76BtoInstanced,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Fo76BtoMultiboundMode {
    Shape,
    Tile,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Fo76BtoNodeLayout {
    Fo4PerShape,
    Fo76Grouped,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ChunkBounds {
    pub level: i32,
    pub w: i32,
    pub s: i32,
    pub e: i32,
    pub n: i32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct LodBounds {
    pub w: i32,
    pub s: i32,
    pub e: i32,
    pub n: i32,
}

fn yes() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct GlobalSettings {
    pub worldspaces: Vec<String>,
    pub lod_min: i32,
    pub lod_max: i32,
    pub stride: Option<i32>,
    pub align: i32,
    #[serde(default, alias = "sw_cell")]
    pub southwest_cell: Option<[i32; 2]>,
    #[serde(default)]
    pub bounds: Option<LodBounds>,
    #[serde(default = "yes")]
    pub use_source_lodsettings: bool,
    pub write_lodsettings: bool,
    pub workers: usize,
    pub season: Option<String>,
    pub chunk: Option<ChunkBounds>,
    #[serde(default = "yes")]
    pub generate_terrain: bool,
    #[serde(default = "yes")]
    pub generate_objects: bool,
    #[serde(default = "yes")]
    pub generate_trees: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TerrainLevel {
    pub quality: f32,
    pub max_vertices: u32,
    pub optimize_unseen: OptimizeUnseen,
    pub diffuse_size: u32,
    pub diffuse_format: Format,
    pub diffuse_mipmap: bool,
    pub normal_size: u32,
    pub normal_format: Format,
    pub normal_mipmap: bool,
    pub normal_rise: f32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TerrainSettings {
    pub levels: [TerrainLevel; 4],
    pub protect_cell_borders: bool,
    pub hide_quads: bool,
    pub skirts: i32,
    pub underside: bool,
    pub heightmaps: bool,
    pub brightness: f32,
    pub contrast: f32,
    pub gamma: [f32; 3],
    pub vertex_color_intensity: f32,
    pub bake_normals: bool,
    pub bake_specular: bool,
    pub default_diffuse_size: Option<u32>,
    pub default_normal_size: Option<u32>,
    #[serde(default = "yes")]
    pub emit_water: bool,
    #[serde(default)]
    pub source: TerrainSource,
    #[serde(default)]
    pub btd_path: Option<String>,
    #[serde(default)]
    pub btd4_path: Option<String>,
}

fn records() -> ObjectSource {
    ObjectSource::Records
}
fn qem4() -> f32 {
    0.35
}
fn qem8() -> f32 {
    0.18
}
fn qem16() -> f32 {
    0.08
}
fn qem32() -> f32 {
    0.03
}
fn meshopt_full() -> [f32; 4] {
    [0.30, 0.12, 0.025, 0.008]
}
fn meshopt_lod() -> [f32; 4] {
    [0.80, 0.55, 0.22, 0.08]
}
fn meshopt_alpha() -> [f32; 4] {
    [0.55, 0.30, 0.08, 0.025]
}
fn meshopt_errors() -> [f32; 4] {
    [0.005, 0.01, 0.025, 0.05]
}
fn sixteen() -> i32 {
    16
}
fn tri_budgets() -> [u32; 4] {
    [220_000, 120_000, 50_000, 20_000]
}
fn ten() -> usize {
    10
}
fn sixty_four() -> u64 {
    64
}
fn two() -> u32 {
    2
}
fn atlas_8192() -> u32 {
    8192
}
fn shape_mode() -> Fo76BtoMultiboundMode {
    Fo76BtoMultiboundMode::Shape
}
fn per_shape() -> Fo76BtoNodeLayout {
    Fo76BtoNodeLayout::Fo4PerShape
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ObjectSettings {
    #[serde(default = "records")]
    pub source: ObjectSource,
    pub build_atlas: bool,
    pub atlas_size: u32,
    #[serde(default)]
    pub atlas_mip_flooding: bool,
    pub uv_range: f32,
    pub diffuse_format: Format,
    pub normal_format: Format,
    pub specular_format: Format,
    pub max_tile_size: u32,
    pub alpha_threshold: u8,
    pub use_alpha_threshold: bool,
    pub use_backlight: bool,
    pub no_vertex_colors: bool,
    pub no_tangents: bool,
    pub remove_unseen_faces: bool,
    #[serde(default)]
    pub qem_decimate_full_model_lod: bool,
    #[serde(default = "qem4")]
    pub qem_lod4_ratio: f32,
    #[serde(default = "qem8")]
    pub qem_lod8_ratio: f32,
    #[serde(default = "qem16")]
    pub qem_lod16_ratio: f32,
    #[serde(default = "qem32")]
    pub qem_lod32_ratio: f32,
    #[serde(default)]
    pub meshopt_decimate_object_lod: bool,
    #[serde(default)]
    pub meshopt_decimate_model_lod: bool,
    #[serde(default = "meshopt_full")]
    pub meshopt_full_model_ratios: [f32; 4],
    #[serde(default = "meshopt_lod")]
    pub meshopt_lod_model_ratios: [f32; 4],
    #[serde(default = "meshopt_alpha")]
    pub meshopt_alpha_ratios: [f32; 4],
    #[serde(default = "meshopt_errors")]
    pub meshopt_target_errors: [f32; 4],
    #[serde(default = "sixteen")]
    pub meshopt_sloppy_from_lod: i32,
    #[serde(default = "tri_budgets")]
    pub meshopt_quad_tri_budgets: [u32; 4],
    #[serde(default = "ten")]
    pub object_lod_top_model_count: usize,
    #[serde(default = "sixty_four")]
    pub object_lod_huge_bto_warn_mb: u64,
    #[serde(default)]
    pub object_lod_model_cache_mb: u64,
    #[serde(default = "yes")]
    pub fo76_bto_include_baked: bool,
    #[serde(default = "yes")]
    pub fo76_bto_include_global_atlas_baked: bool,
    #[serde(default = "yes")]
    pub fo76_bto_include_remeshed_baked: bool,
    #[serde(default = "yes")]
    pub fo76_bto_include_instances: bool,
    #[serde(default = "yes")]
    pub fo76_bto_include_tree_instances: bool,
    #[serde(default)]
    pub fo76_bto_atlas_pages: bool,
    #[serde(default)]
    pub fo76_bto_merge_atlassed_shapes: bool,
    #[serde(default)]
    pub fo76_bto_atlas_min_tile_size: u32,
    #[serde(default)]
    pub fo76_bto_atlas_min_foliage_tile_size: u32,
    #[serde(default)]
    pub fo76_bto_atlas_foliage_page_size: u32,
    #[serde(default)]
    pub fo76_bto_atlas_foliage_max_tile_size: u32,
    #[serde(default)]
    pub fo76_bto_atlas_min_alpha_tested_tile_size: u32,
    #[serde(default)]
    pub fo76_bto_atlas_alpha_tested_page_size: u32,
    #[serde(default)]
    pub fo76_bto_atlas_alpha_tested_max_tile_size: u32,
    #[serde(default)]
    pub fo76_bto_atlas_from_lod: Option<i32>,
    #[serde(default)]
    pub fo76_bto_tree_billboard_from_lod: Option<i32>,
    #[serde(default = "shape_mode")]
    pub fo76_bto_multibound_mode: Fo76BtoMultiboundMode,
    #[serde(default = "per_shape")]
    pub fo76_bto_node_layout: Fo76BtoNodeLayout,
    #[serde(default = "two")]
    pub fo76_bto_instanced_min_count: u32,
    #[serde(default = "atlas_8192")]
    pub fo76_bto_instanced_atlas_size: u32,
    #[serde(default)]
    pub instance_records: bool,
    #[serde(default)]
    pub fo76_bto_pbr_maps: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TreeSettings {
    pub trees_3d: bool,
    pub generate_billboards: bool,
    pub billboard_atlas_size: u32,
    pub billboard_brightness: f32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct GrassSettings {
    pub enabled: bool,
    pub spacings: [f32; 4],
    pub min_alpha: f32,
}

impl Default for GrassSettings {
    fn default() -> Self {
        Self { enabled: false, spacings: [0.0; 4], min_alpha: 0.35 }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LodSettings {
    pub global: GlobalSettings,
    pub terrain: TerrainSettings,
    pub objects: ObjectSettings,
    pub trees: TreeSettings,
    #[serde(default)]
    pub grass: GrassSettings,
}

impl LodSettings {
    pub fn fo4_default() -> Self {
        let level = |quality: f32, diffuse_mipmap: bool| TerrainLevel {
            quality,
            max_vertices: 32767,
            optimize_unseen: OptimizeUnseen::Off,
            diffuse_size: 256,
            diffuse_format: Format::Bc1,
            diffuse_mipmap,
            normal_size: 256,
            normal_format: Format::Bc1,
            normal_mipmap: false,
            normal_rise: 1.0,
        };
        Self {
            global: GlobalSettings {
                worldspaces: Vec::new(),
                lod_min: 4,
                lod_max: 32,
                stride: None,
                align: 0,
                southwest_cell: None,
                bounds: None,
                use_source_lodsettings: true,
                write_lodsettings: true,
                workers: 0,
                season: None,
                chunk: None,
                generate_terrain: true,
                generate_objects: true,
                generate_trees: true,
            },
            terrain: TerrainSettings {
                levels: [level(10.0, true), level(15.0, false), level(20.0, false), level(25.0, false)],
                protect_cell_borders: true,
                hide_quads: false,
                skirts: 256,
                underside: false,
                heightmaps: false,
                brightness: 0.0,
                contrast: 1.0,
                gamma: [1.0, 1.0, 1.0],
                vertex_color_intensity: 1.0,
                bake_normals: false,
                bake_specular: false,
                default_diffuse_size: Some(128),
                default_normal_size: Some(128),
                emit_water: true,
                source: TerrainSource::Land,
                btd_path: None,
                btd4_path: None,
            },
            objects: ObjectSettings {
                source: ObjectSource::Records,
                build_atlas: true,
                atlas_size: 4096,
                atlas_mip_flooding: false,
                uv_range: 1.5,
                diffuse_format: Format::Bc2,
                normal_format: Format::Bc1,
                specular_format: Format::Bc5,
                max_tile_size: 512,
                alpha_threshold: 128,
                use_alpha_threshold: true,
                use_backlight: false,
                no_vertex_colors: false,
                no_tangents: false,
                remove_unseen_faces: true,
                qem_decimate_full_model_lod: false,
                qem_lod4_ratio: qem4(),
                qem_lod8_ratio: qem8(),
                qem_lod16_ratio: qem16(),
                qem_lod32_ratio: qem32(),
                meshopt_decimate_object_lod: false,
                meshopt_decimate_model_lod: false,
                meshopt_full_model_ratios: meshopt_full(),
                meshopt_lod_model_ratios: meshopt_lod(),
                meshopt_alpha_ratios: meshopt_alpha(),
                meshopt_target_errors: meshopt_errors(),
                meshopt_sloppy_from_lod: 16,
                meshopt_quad_tri_budgets: tri_budgets(),
                object_lod_top_model_count: 10,
                object_lod_huge_bto_warn_mb: 64,
                object_lod_model_cache_mb: 0,
                fo76_bto_include_baked: true,
                fo76_bto_include_global_atlas_baked: true,
                fo76_bto_include_remeshed_baked: true,
                fo76_bto_include_instances: true,
                fo76_bto_include_tree_instances: true,
                fo76_bto_atlas_pages: false,
                fo76_bto_merge_atlassed_shapes: false,
                fo76_bto_atlas_min_tile_size: 0,
                fo76_bto_atlas_min_foliage_tile_size: 0,
                fo76_bto_atlas_foliage_page_size: 0,
                fo76_bto_atlas_foliage_max_tile_size: 0,
                fo76_bto_atlas_min_alpha_tested_tile_size: 0,
                fo76_bto_atlas_alpha_tested_page_size: 0,
                fo76_bto_atlas_alpha_tested_max_tile_size: 0,
                fo76_bto_atlas_from_lod: None,
                fo76_bto_tree_billboard_from_lod: None,
                fo76_bto_multibound_mode: Fo76BtoMultiboundMode::Shape,
                fo76_bto_node_layout: Fo76BtoNodeLayout::Fo4PerShape,
                fo76_bto_instanced_min_count: 2,
                fo76_bto_instanced_atlas_size: 8192,
                instance_records: false,
                fo76_bto_pbr_maps: false,
            },
            trees: TreeSettings { trees_3d: true, generate_billboards: false, billboard_atlas_size: 2048, billboard_brightness: 1.0 },
            grass: GrassSettings::default(),
        }
    }
}

pub fn default_settings_json() -> String {
    serde_json::to_string(&LodSettings::fo4_default()).expect("settings serialize")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT_JSON: &str = r#"{"global":{"worldspaces":[],"lod_min":4,"lod_max":32,"stride":null,"align":0,"southwest_cell":null,"bounds":null,"use_source_lodsettings":true,"write_lodsettings":true,"workers":0,"season":null,"chunk":null,"generate_terrain":true,"generate_objects":true,"generate_trees":true},"terrain":{"levels":[{"quality":10.0,"max_vertices":32767,"optimize_unseen":"Off","diffuse_size":256,"diffuse_format":"Bc1","diffuse_mipmap":true,"normal_size":256,"normal_format":"Bc1","normal_mipmap":false,"normal_rise":1.0},{"quality":15.0,"max_vertices":32767,"optimize_unseen":"Off","diffuse_size":256,"diffuse_format":"Bc1","diffuse_mipmap":false,"normal_size":256,"normal_format":"Bc1","normal_mipmap":false,"normal_rise":1.0},{"quality":20.0,"max_vertices":32767,"optimize_unseen":"Off","diffuse_size":256,"diffuse_format":"Bc1","diffuse_mipmap":false,"normal_size":256,"normal_format":"Bc1","normal_mipmap":false,"normal_rise":1.0},{"quality":25.0,"max_vertices":32767,"optimize_unseen":"Off","diffuse_size":256,"diffuse_format":"Bc1","diffuse_mipmap":false,"normal_size":256,"normal_format":"Bc1","normal_mipmap":false,"normal_rise":1.0}],"protect_cell_borders":true,"hide_quads":false,"skirts":256,"underside":false,"heightmaps":false,"brightness":0.0,"contrast":1.0,"gamma":[1.0,1.0,1.0],"vertex_color_intensity":1.0,"bake_normals":false,"bake_specular":false,"default_diffuse_size":128,"default_normal_size":128,"emit_water":true,"source":"land","btd_path":null,"btd4_path":null},"objects":{"source":"records","build_atlas":true,"atlas_size":4096,"atlas_mip_flooding":false,"uv_range":1.5,"diffuse_format":"Bc2","normal_format":"Bc1","specular_format":"Bc5","max_tile_size":512,"alpha_threshold":128,"use_alpha_threshold":true,"use_backlight":false,"no_vertex_colors":false,"no_tangents":false,"remove_unseen_faces":true,"qem_decimate_full_model_lod":false,"qem_lod4_ratio":0.35,"qem_lod8_ratio":0.18,"qem_lod16_ratio":0.08,"qem_lod32_ratio":0.03,"meshopt_decimate_object_lod":false,"meshopt_decimate_model_lod":false,"meshopt_full_model_ratios":[0.3,0.12,0.025,0.008],"meshopt_lod_model_ratios":[0.8,0.55,0.22,0.08],"meshopt_alpha_ratios":[0.55,0.3,0.08,0.025],"meshopt_target_errors":[0.005,0.01,0.025,0.05],"meshopt_sloppy_from_lod":16,"meshopt_quad_tri_budgets":[220000,120000,50000,20000],"object_lod_top_model_count":10,"object_lod_huge_bto_warn_mb":64,"object_lod_model_cache_mb":0,"fo76_bto_include_baked":true,"fo76_bto_include_global_atlas_baked":true,"fo76_bto_include_remeshed_baked":true,"fo76_bto_include_instances":true,"fo76_bto_include_tree_instances":true,"fo76_bto_atlas_pages":false,"fo76_bto_merge_atlassed_shapes":false,"fo76_bto_atlas_min_tile_size":0,"fo76_bto_atlas_min_foliage_tile_size":0,"fo76_bto_atlas_foliage_page_size":0,"fo76_bto_atlas_foliage_max_tile_size":0,"fo76_bto_atlas_min_alpha_tested_tile_size":0,"fo76_bto_atlas_alpha_tested_page_size":0,"fo76_bto_atlas_alpha_tested_max_tile_size":0,"fo76_bto_atlas_from_lod":null,"fo76_bto_tree_billboard_from_lod":null,"fo76_bto_multibound_mode":"shape","fo76_bto_node_layout":"fo4_per_shape","fo76_bto_instanced_min_count":2,"fo76_bto_instanced_atlas_size":8192,"instance_records":false,"fo76_bto_pbr_maps":false},"trees":{"trees_3d":true,"generate_billboards":false,"billboard_atlas_size":2048,"billboard_brightness":1.0},"grass":{"enabled":false,"spacings":[0.0,0.0,0.0,0.0],"min_alpha":0.35}}"#;

    #[test]
    fn default_json_round_trips_and_has_the_fixed_length() {
        let text = default_settings_json();
        assert_eq!(text, DEFAULT_JSON);
        let back: LodSettings = serde_json::from_str(&text).unwrap();
        assert_eq!(back, LodSettings::fo4_default());
    }

    #[test]
    fn serde_defaults_fill_removed_keys() {
        let mut value: serde_json::Value = serde_json::from_str(&default_settings_json()).unwrap();
        let global = value["global"].as_object_mut().unwrap();
        for key in ["southwest_cell", "bounds", "use_source_lodsettings"] {
            global.remove(key);
        }
        value.as_object_mut().unwrap().remove("grass");
        let objects = value["objects"].as_object_mut().unwrap();
        objects.retain(|key, _| {
            !(key == "source"
                || key == "atlas_mip_flooding"
                || key.starts_with("qem_")
                || key.starts_with("meshopt_")
                || key.starts_with("object_lod_")
                || key.starts_with("fo76_bto_")
                || key == "instance_records")
        });
        value["_comment"] = serde_json::json!("an optional mod");
        let back: LodSettings = serde_json::from_value(value).unwrap();
        assert_eq!(back, LodSettings::fo4_default());
    }
}
