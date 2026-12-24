use serde::{Deserialize, Serialize};

use super::mesh::SetupMesh;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[repr(u8)]
pub enum BufferType {
    Display = 0,
    StaticDisplay = 1,
    SimCloth = 2,
    Scratch = 3,
}

impl Default for BufferType {
    fn default() -> Self {
        Self::Display
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BufferSetupObject {
    #[serde(default)]
    pub name: String,
    pub buffer_type: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup_mesh: Option<SetupMesh>,
    #[serde(default = "r#true")]
    pub has_normals: bool,
    #[serde(default)]
    pub has_tangents: bool,
    #[serde(default)]
    pub has_bitangents: bool,
    #[serde(default)]
    pub has_triangles: bool,
}

impl Default for BufferSetupObject {
    fn default() -> Self {
        Self {
            name: String::new(),
            buffer_type: BufferType::Display as u8,
            setup_mesh: None,
            has_normals: true,
            has_tangents: false,
            has_bitangents: false,
            has_triangles: false,
        }
    }
}

/// With `bind_world` filled, the transform set is also the blob's `hkaSkeleton`: vanilla FO4 cloth carries one whose
/// bone count equals `numTransforms`, and its bone names bind transforms to the game skeleton.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TransformSetSetupObject {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub bone_names: Vec<String>,
    #[serde(default)]
    pub skeleton_name: String,
    /// Parent per bone (index into `bone_names`, -1 for roots); parents precede children.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parent_indices: Vec<i32>,
    /// Model-space bind (reference) transform per bone, Havok column-major 4x4.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bind_world: Vec<[f32; 16]>,
}

fn r#true() -> bool {
    true
}
