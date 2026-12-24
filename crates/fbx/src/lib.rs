//! Binary FBX 7.4 import and export, in pure Rust over `fbxcel`, with no Autodesk FBX SDK dependency.

mod math;
pub mod read;
pub mod write;

pub use math::{Mat4, rotation_matrix_to_euler};
pub use read::{FbxMeshData, extract_fbx_meshes, extract_fbx_meshes_from_bytes, fbx_unit_scale};
pub use write::{ExportBone, ExportScene, ExportShape, ExportSkin, FbxExportOptions, build_weld_map, write_fbx, write_fbx_file};

#[derive(Debug, thiserror::Error)]
pub enum FbxError {
    #[error("FBX file not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
}
