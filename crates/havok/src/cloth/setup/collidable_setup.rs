use serde::{Deserialize, Serialize};

use super::types::VertexSelectionInput;

pub type Vec4 = [f32; 4];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapsuleShapeSetup {
    pub start: Vec4,
    pub end: Vec4,
    pub big_radius: f32,
    pub small_radius: f32,
}

impl Default for CapsuleShapeSetup {
    fn default() -> Self {
        Self {
            start: [0.0; 4],
            end: [0.0; 4],
            big_radius: 0.0,
            small_radius: 0.0,
        }
    }
}

/// Convex hull of two spheres with different radii; centers are bone-local. `bake.rs` derives the runtime cone geometry
/// from these four inputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaperedCapsuleShapeSetup {
    pub small: Vec4,
    pub big: Vec4,
    pub small_radius: f32,
    pub big_radius: f32,
}

impl Default for TaperedCapsuleShapeSetup {
    fn default() -> Self {
        Self {
            small: [0.0; 4],
            big: [0.0; 4],
            small_radius: 0.0,
            big_radius: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ShapeSetup {
    Capsule(CapsuleShapeSetup),
    TaperedCapsule(TaperedCapsuleShapeSetup),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CollidableSetup {
    #[serde(default)]
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shape: Option<CapsuleShapeSetup>,
    /// Takes precedence over `shape`; the two are mutually exclusive in practice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tapered_shape: Option<TaperedCapsuleShapeSetup>,
    #[serde(default)]
    pub colliding_particles: VertexSelectionInput,
    #[serde(default)]
    pub driving_bone_name: String,
    #[serde(default)]
    pub pinch_detection_enabled: bool,
    #[serde(default)]
    pub pinch_detection_priority: i32,
    #[serde(default)]
    pub pinch_detection_radius: f32,
}

impl Default for CollidableSetup {
    fn default() -> Self {
        Self {
            name: String::new(),
            shape: None,
            tapered_shape: None,
            colliding_particles: VertexSelectionInput::default(),
            driving_bone_name: String::new(),
            pinch_detection_enabled: false,
            pinch_detection_priority: 0,
            pinch_detection_radius: 0.0,
        }
    }
}
