use crate::descriptors::BBox;
use crate::objects::geometry::LodGeometry;
use crate::objects::object_lod::SegmentDesc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderKind {
    Lighting,
    Effect,
    None,
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ShapeFlags: u32 {
        const IS_PASSTHRU = 0x00001;
        const IS_GROUP = 0x00002;
        const IS_HIGH_DETAIL = 0x00004;
        const IS_GRASS = 0x00008;
        const HAS_VERTEX_COLOR = 0x00010;
        const ALL_WHITE = 0x00020;
        const IS_DOUBLE_SIDED = 0x00040;
        const IS_ALPHA = 0x00080;
        const IS_DECAL = 0x00100;
        const HAS_LOD_FLAG = 0x00200;
        const IS_GREYSCALE_TO_PALETTE = 0x00400;
        const IS_GREYSCALE_TO_ALPHA = 0x00800;
        const IS_TREE = 0x01000;
        const IS_FLAT_TRUNK = 0x02000;
        const IS_TRUNK = 0x04000;
        const IS_CROWN = 0x08000;
        const IS_BILLBOARD = 0x10000;
        const HAS_VERTEX_ALPHA = 0x20000;
        const CASTS_SHADOWS = 0x40000;
    }
}

#[derive(Clone)]
pub struct ShapeDesc {
    pub name: String,
    pub static_model: String,
    pub geometry: LodGeometry,
    pub flags: ShapeFlags,
    pub textures: [String; 10],
    pub source_materials: Vec<String>,
    pub textures_key: String,
    pub texture_clamp_mode: u32,
    pub alpha_threshold: u8,
    pub alpha_flags: u16,
    pub backlight_power: f32,
    pub specular_strength: f32,
    pub smoothness: f32,
    pub grayscale_to_palette_scale: f32,
    pub enable_parent: u32,
    pub shader_type: ShaderKind,
    pub x: f32,
    pub y: f32,
    pub bounding_box: BBox,
    pub segments: Vec<SegmentDesc>,
    pub uv_scale: [f32; 2],
    pub uv_offset: [f32; 2],
    pub ref_flags: u32,
    pub node_transform: [[f32; 4]; 4],
    pub node_scale: f32,
    pub translation: [f32; 3],
    pub rotation: [[f32; 3]; 3],
    pub bto_translation: Option<[f32; 3]>,
    pub bto_scale: Option<f32>,
}

// The atlas key rules live with the atlas, whose read side they are.
pub use crate::atlas::atlas::{atlas_build_key, atlas_get_key, get_normal_texture_name};
