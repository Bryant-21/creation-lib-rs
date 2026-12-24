//! NIF editing operations (typed port of `creation_lib/nif/operations`).

pub mod access;
pub mod actions;
pub mod blocks;
pub mod bsx_flags;
pub mod cloth_skin_bind;
pub mod collision;
pub mod collision_materials;
pub mod collision_mesh;
pub mod collision_parts;
pub mod collision_shapes;
pub mod copy;
pub mod import;
pub mod mesh;
pub mod mopp_compiler;
pub mod nif_file_ext;
pub mod normals;
pub mod sanitize;
pub mod skeleton;
pub mod shape_geometry;
pub mod skinning;
pub mod strips;
pub mod tangent_space;
pub mod texture;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OperationResult {
    pub success: bool,
    pub description: String,
    pub modified_block_ids: Vec<usize>,
    pub warnings: Vec<String>,
}

impl OperationResult {
    pub fn ok(description: impl Into<String>, modified: Vec<usize>) -> Self {
        Self {
            success: true,
            description: description.into(),
            modified_block_ids: modified,
            warnings: Vec::new(),
        }
    }

    pub fn fail(description: impl Into<String>) -> Self {
        Self {
            success: false,
            description: description.into(),
            ..Self::default()
        }
    }

    pub fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings = warnings;
        self
    }
}
