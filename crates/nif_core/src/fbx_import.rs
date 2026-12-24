//! FBX meshes into BSTriShapes, reading through `fbx_native` instead of the Autodesk SDK. Port of
//! `creation_lib.fbx.import_fbx`.

use std::path::Path;

use fbx_native::{FbxMeshData, extract_fbx_meshes};

use crate::model::{NifFile, NifValue};
use crate::operations::access::{array, rotation_value, triangle_value, vec3_value};
use crate::skin::pack::{pack_static_vertex_data, recompute_tangents_lengyel, vertex_desc_static};

fn set_geometry(nif: &mut NifFile, block_id: usize, mesh: &FbxMeshData) {
    let (tangents, bitangents) = recompute_tangents_lengyel(&mesh.vertices, &mesh.normals, &mesh.uvs, &mesh.triangles);
    let block = &mut nif.blocks[block_id];
    // A BSTriShape writes its vertices as its Vertex Desc lays them out: without one it saves none.
    if !matches!(block.get_field("Vertex Desc"), Some(NifValue::UInt(1..)) | Some(NifValue::Int(1..))) {
        block.set_field("Vertex Desc", NifValue::UInt(vertex_desc_static(false) as u64));
    }
    block.set_field("Vertex Data", NifValue::Array(pack_static_vertex_data(&mesh.vertices, &mesh.normals, &tangents, &bitangents, &mesh.uvs, None)));
    block.set_field("Num Vertices", NifValue::UInt(mesh.vertices.len() as u64));
    block.set_field("Triangles", NifValue::Array(mesh.triangles.iter().map(|t| triangle_value(t.map(i64::from))).collect()));
    block.set_field("Num Triangles", NifValue::UInt(mesh.triangles.len() as u64));
}

fn load(path: &Path, bake_transforms: bool) -> Result<Vec<FbxMeshData>, String> {
    let meshes = extract_fbx_meshes(path, bake_transforms).map_err(|e| format!("Failed to load FBX: {e}"))?;
    if meshes.is_empty() {
        return Err("No meshes found in FBX file".into());
    }
    Ok(meshes)
}

/// Replaces `block_id`'s geometry with every FBX mesh merged (transforms baked); returns the vertex count.
pub fn import_fbx_to_shape(nif: &mut NifFile, block_id: usize, path: &Path) -> Result<usize, String> {
    nif.get_block(block_id).ok_or_else(|| format!("Block {block_id} not found"))?;
    let meshes = load(path, true)?;
    let mut merged = FbxMeshData {
        name: path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        vertices: Vec::new(),
        triangles: Vec::new(),
        normals: Vec::new(),
        uvs: Vec::new(),
        bone_names: Vec::new(),
        bone_indices: Vec::new(),
        weights: Vec::new(),
        bone_parents: Vec::new(),
        translation: [0.0; 3],
        rotation: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        scale: 1.0,
        materials: Vec::new(),
        triangle_materials: Vec::new(),
    };
    for mesh in meshes {
        let offset = merged.vertices.len() as u32;
        merged.triangles.extend(mesh.triangles.iter().map(|t| t.map(|i| i + offset)));
        merged.vertices.extend(mesh.vertices);
        merged.normals.extend(mesh.normals);
        merged.uvs.extend(mesh.uvs);
    }
    set_geometry(nif, block_id, &merged);
    Ok(merged.vertices.len())
}

/// Splits `mesh` into one mesh per material its triangles use, each named `<mesh>_<material>`. A one-material mesh is returned as is.
fn by_material(mesh: FbxMeshData) -> Vec<FbxMeshData> {
    let mut used: Vec<u32> = mesh.triangle_materials.clone();
    used.sort_unstable();
    used.dedup();
    if used.len() < 2 {
        return vec![mesh];
    }
    used.iter()
        .map(|&m| {
            let mut index = std::collections::HashMap::new();
            let mut part = FbxMeshData { vertices: Vec::new(), normals: Vec::new(), uvs: Vec::new(), triangles: Vec::new(), bone_indices: Vec::new(), weights: Vec::new(), ..mesh.clone() };
            for (t, _) in mesh.triangles.iter().zip(&mesh.triangle_materials).filter(|(_, tm)| **tm == m) {
                let corners = t.map(|i| {
                    *index.entry(i).or_insert_with(|| {
                        let i = i as usize;
                        part.vertices.push(mesh.vertices[i]);
                        part.normals.push(mesh.normals[i]);
                        part.uvs.push(mesh.uvs[i]);
                        part.vertices.len() as u32 - 1
                    })
                });
                part.triangles.push(corners);
            }
            let material = mesh.materials.get(m as usize).cloned().unwrap_or_else(|| format!("Material{m}"));
            part.name = format!("{}_{material}", mesh.name);
            part.triangle_materials = vec![0; part.triangles.len()];
            part.materials = vec![material];
            part
        })
        .collect()
}

/// Adds one BSTriShape per FBX mesh and material (FO4 gives a shape one material) under the first NiNode/BSFadeNode.
pub fn import_fbx_scene(nif: &mut NifFile, path: &Path) -> Result<usize, String> {
    let root = nif.blocks.iter().position(|b| matches!(b.type_name.as_str(), "NiNode" | "BSFadeNode")).ok_or("No root NiNode found in NIF")?;
    let meshes: Vec<FbxMeshData> = load(path, false)?.into_iter().flat_map(by_material).collect();
    let mut children = array(nif.blocks[root].get_field("Children")).to_vec();
    for mesh in &meshes {
        let id = nif.add_block("BSTriShape", None);
        set_geometry(nif, id, mesh);
        let block = &mut nif.blocks[id];
        block.set_field("Name", NifValue::String(mesh.name.clone()));
        block.set_field("Translation", vec3_value(mesh.translation));
        block.set_field("Rotation", rotation_value(mesh.rotation));
        block.set_field("Scale", NifValue::Float(mesh.scale));
        children.push(NifValue::Ref(id as i32));
    }
    let root = &mut nif.blocks[root];
    root.set_field("Num Children", NifValue::UInt(children.len() as u64));
    root.set_field("Children", NifValue::Array(children));
    Ok(meshes.len())
}

#[cfg(test)]
mod tests {
    use fbx_native::{ExportScene, ExportShape, FbxExportOptions, write_fbx_file};

    use super::*;
    use crate::operations::access::{ref_list, triangle_indices, vertex_positions};

    fn shape(name: &str, offset: f32) -> ExportShape {
        ExportShape {
            name: name.into(),
            vertices: vec![[offset, 0.0, 0.0], [offset + 1.0, 0.0, 0.0], [offset, 1.0, 0.0]],
            normals: Some(vec![[0.0, 0.0, 1.0]; 3]),
            uvs: Some(vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]),
            triangles: vec![[0, 1, 2]],
            ..Default::default()
        }
    }

    #[test]
    fn a_mesh_of_two_materials_splits_into_one_mesh_each() {
        let mut quad = extract_fbx_meshes_from_test_quad();
        quad.materials = vec!["Paint".into(), "Glass".into()];
        quad.triangle_materials = vec![0, 1];
        let parts = by_material(quad.clone());
        assert_eq!(parts.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Quad_Paint", "Quad_Glass"]);
        assert!(parts.iter().all(|p| p.vertices.len() == 3 && p.triangles == [[0, 1, 2]] && p.normals.len() == 3 && p.uvs.len() == 3));
        assert_eq!(parts[1].vertices, [quad.vertices[0], quad.vertices[2], quad.vertices[3]]);
        quad.triangle_materials = vec![1, 1];
        assert_eq!(by_material(quad).len(), 1, "one material used: the mesh as it is");
    }

    fn extract_fbx_meshes_from_test_quad() -> FbxMeshData {
        FbxMeshData {
            name: "Quad".into(),
            vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            bone_names: Vec::new(),
            bone_indices: Vec::new(),
            weights: Vec::new(),
            bone_parents: Vec::new(),
            translation: [0.0; 3],
            rotation: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            scale: 1.0,
            materials: Vec::new(),
            triangle_materials: vec![0, 0],
        }
    }

    #[test]
    fn imports_scene_shapes_and_merged_shape() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("two.fbx");
        let scene = ExportScene { bones: Vec::new(), shapes: vec![shape("A", 0.0), shape("B", 5.0)] };
        let options = FbxExportOptions { include_skeleton: false, include_weights: false, include_materials: false, axis_conversion: false };
        write_fbx_file(&scene, options, &path).unwrap();

        let mut nif = NifFile::new("fo4");
        assert_eq!(import_fbx_scene(&mut nif, &path), Ok(2));
        let children = ref_list(nif.blocks[0].get_field("Children"));
        assert_eq!(children.len(), 2);
        let first = &nif.blocks[children[0] as usize];
        assert_eq!((first.type_name.as_str(), first.get_field("Name")), ("BSTriShape", Some(&NifValue::String("A".into()))));
        assert_eq!(vertex_positions(first).unwrap().len(), 3);

        let target = children[1] as usize;
        assert_eq!(import_fbx_to_shape(&mut nif, target, &path), Ok(6));
        assert_eq!(triangle_indices(&nif.blocks[target]).unwrap(), [[0, 1, 2], [3, 4, 5]]);
        assert_eq!(nif.blocks[target].get_field("Num Vertices"), Some(&NifValue::UInt(6)));

        assert_eq!(import_fbx_to_shape(&mut nif, 99, &path), Err("Block 99 not found".into()));
        assert!(import_fbx_scene(&mut nif, &tmp.path().join("missing.fbx")).unwrap_err().starts_with("Failed to load FBX"));
    }
}
