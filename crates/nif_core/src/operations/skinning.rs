//! Promotes plain BSTriShape meshes to skinned meshes (bone node, skin instance, bone data, skinned vertex descriptor and per-vertex weights).

use super::access::{array, ref_id, rotation_value, structure, vec3_value};
use crate::model::{NifFile, NifValue};
use crate::schema::SCHEMA;

pub const VF_SKINNED: u64 = 0x0040;
/// Skinning data adds 4 half-float weights (8 B) and 4 byte indices (4 B).
pub const SKIN_DWORDS: u64 = 3;
/// `Skinned` bit of the FO4/Skyrim shader flags 1; without it the mesh renders rigid or not at all.
const SHADER_FLAG1_SKINNED: u64 = 0x02;

pub type Mat3 = [[f32; 3]; 3];
pub type Mat4 = [[f32; 4]; 4];

pub const IDENTITY3: Mat3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
pub const IDENTITY4: Mat4 = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

fn mat3_value(m: &Mat3) -> NifValue {
    rotation_value(m.map(|row| row.map(f64::from)))
}

fn set_children(nif: &mut NifFile, parent_id: usize, child: usize) -> Result<(), String> {
    let parent = nif
        .blocks
        .get_mut(parent_id)
        .ok_or_else(|| format!("parent block {parent_id} not found"))?;
    let mut children = array(parent.get_field("Children")).to_vec();
    children.push(NifValue::Ref(child as i32));
    let count = children.len() as u64;
    parent.set_field("Children", NifValue::Array(children));
    parent.set_field("Num Children", NifValue::UInt(count));
    Ok(())
}

pub fn add_bone_node(
    nif: &mut NifFile,
    name: &str,
    translation: [f32; 3],
    rotation: Option<Mat3>,
    scale: f32,
    parent_id: usize,
) -> Result<usize, String> {
    if nif.get_block(parent_id).is_none() {
        // Check the parent before creating the node so the file stays untouched on this error.
        return Err(format!("parent block {parent_id} not found"));
    }
    let id = nif.add_block_zeroed(
        "NiNode",
        [
            ("Name", NifValue::String(name.to_string())),
            ("Translation", vec3_value(translation.map(f64::from))),
            ("Rotation", mat3_value(&rotation.unwrap_or(IDENTITY3))),
            ("Scale", NifValue::Float(f64::from(scale))),
            ("Flags", NifValue::UInt(14)),
        ],
    );
    set_children(nif, parent_id, id)?;
    Ok(id)
}

fn bone_data_entry(inv_bind: &Mat4) -> NifValue {
    let rotation: Mat3 = std::array::from_fn(|i| std::array::from_fn(|j| inv_bind[i][j]));
    structure([
        (
            "Bounding Sphere",
            structure([
                ("Center", vec3_value([0.0; 3])),
                ("Radius", NifValue::Float(0.0)),
            ]),
        ),
        ("Rotation", mat3_value(&rotation)),
        (
            "Translation",
            vec3_value([inv_bind[0][3], inv_bind[1][3], inv_bind[2][3]].map(f64::from)),
        ),
        ("Scale", NifValue::Float(1.0)),
    ])
}

pub fn vertex_desc_enable_skinning(desc: u64) -> u64 {
    let stride = desc & 0xF;
    let new_stride = stride + SKIN_DWORDS;
    let mut desc = desc & !0xF;
    desc &= !(0xF << 28);
    desc |= new_stride & 0xF;
    desc |= (stride & 0xF) << 28;
    desc | (VF_SKINNED << 44)
}

fn mark_shader_skinned(nif: &mut NifFile, shape_id: usize) {
    let Some(shader_id) = nif.ref_index(shape_id, "Shader Property") else {
        return;
    };
    let shader = &mut nif.blocks[shader_id];
    if !matches!(
        shader.type_name.as_str(),
        "BSLightingShaderProperty" | "BSEffectShaderProperty"
    ) {
        return;
    }
    let flags = shader
        .get_field("Shader Flags 1")
        .map(|v| v.as_i64() as u64)
        .unwrap_or(0);
    if flags & SHADER_FLAG1_SKINNED == 0 {
        shader.set_field("Shader Flags 1", NifValue::UInt(flags | SHADER_FLAG1_SKINNED));
    }
}

/// Promotes an unskinned BSTriShape; returns the new `BSSkin::Instance` id. `inv_bind_transforms` default to identity,
/// correct when the bones sit at the mesh origin.
pub fn make_shape_skinned(
    nif: &mut NifFile,
    shape_id: usize,
    bone_ids: &[usize],
    skeleton_root_id: usize,
    inv_bind_transforms: Option<&[Mat4]>,
) -> Result<usize, String> {
    if bone_ids.is_empty() {
        return Err("make_shape_skinned requires at least one bone".into());
    }
    let shape = nif
        .get_block(shape_id)
        .ok_or_else(|| format!("shape block {shape_id} not found"))?;
    if !SCHEMA.is_subtype_of(&shape.type_name, "BSTriShape") {
        return Err(format!(
            "block {shape_id} is {}, expected BSTriShape",
            shape.type_name
        ));
    }
    if let Some(existing) = shape.get_field("Skin")
        && ref_id(existing) >= 0
    {
        return Err(format!(
            "shape {shape_id} already has a skin (block {}); this function only promotes unskinned shapes",
            ref_id(existing)
        ));
    }
    let n_bones = bone_ids.len();
    let identity = vec![IDENTITY4; n_bones];
    let inv_binds = inv_bind_transforms.unwrap_or(&identity);
    if inv_binds.len() != n_bones {
        return Err(format!(
            "inv_bind_transforms length {} != bone count {n_bones}",
            inv_binds.len()
        ));
    }

    let bone_list: Vec<NifValue> = inv_binds.iter().map(bone_data_entry).collect();
    let bone_data = nif.add_block_zeroed(
        "BSSkin::BoneData",
        [
            ("Num Bones", NifValue::UInt(n_bones as u64)),
            ("Bone List", NifValue::Array(bone_list)),
        ],
    );
    let skin_instance = nif.add_block_zeroed(
        "BSSkin::Instance",
        [
            ("Skeleton Root", NifValue::Ref(skeleton_root_id as i32)),
            ("Data", NifValue::Ref(bone_data as i32)),
            ("Num Bones", NifValue::UInt(n_bones as u64)),
            (
                "Bones",
                NifValue::Array(bone_ids.iter().map(|b| NifValue::Ref(*b as i32)).collect()),
            ),
            ("Num Scales", NifValue::UInt(0)),
            ("Scales", NifValue::Array(Vec::new())),
        ],
    );

    let shape = &mut nif.blocks[shape_id];
    shape.set_field("Skin", NifValue::Ref(skin_instance as i32));
    let desc = shape.get_field("Vertex Desc").map(|v| v.as_i64() as u64).unwrap_or(0);
    let new_desc = vertex_desc_enable_skinning(desc);
    shape.set_field("Vertex Desc", NifValue::UInt(new_desc));

    mark_shader_skinned(nif, shape_id);

    let shape = &mut nif.blocks[shape_id];
    if let Some(NifValue::Array(vertex_data)) = shape.get_field_mut("Vertex Data") {
        for vd in vertex_data.iter_mut() {
            if let NifValue::Struct(fields) = vd {
                fields
                    .entry("Bone Weights".to_string())
                    .or_insert_with(|| NifValue::Array(vec![NifValue::Float(0.0); 4]));
                fields
                    .entry("Bone Indices".to_string())
                    .or_insert_with(|| NifValue::Array(vec![NifValue::UInt(0); 4]));
            }
        }
    }
    let num_verts = shape.get_field("Num Vertices").map_or(0, |v| v.as_usize()) as u64;
    let num_tris = shape.get_field("Num Triangles").map_or(0, |v| v.as_usize()) as u64;
    let stride = new_desc & 0xF;
    shape.set_field(
        "Data Size",
        NifValue::UInt(stride * num_verts * 4 + num_tris * 6),
    );
    Ok(skin_instance)
}

/// Weight every vertex 1.0 to `bone_local_index` (position in the skin's `Bones`).
pub fn set_rigid_weights(
    nif: &mut NifFile,
    shape_id: usize,
    bone_local_index: u32,
) -> Result<(), String> {
    let shape = nif
        .blocks
        .get_mut(shape_id)
        .ok_or_else(|| format!("shape block {shape_id} not found"))?;
    if let Some(NifValue::Array(vertex_data)) = shape.get_field_mut("Vertex Data") {
        for vd in vertex_data.iter_mut() {
            if let NifValue::Struct(fields) = vd {
                fields.insert(
                    "Bone Weights".into(),
                    NifValue::Array(
                        [1.0, 0.0, 0.0, 0.0].map(NifValue::Float).to_vec(),
                    ),
                );
                fields.insert(
                    "Bone Indices".into(),
                    NifValue::Array(
                        [bone_local_index as u64, 0, 0, 0].map(NifValue::UInt).to_vec(),
                    ),
                );
            }
        }
    }
    Ok(())
}

pub fn convert_to_sub_index_tri_shape(nif: &mut NifFile, shape_id: usize) -> Result<(), String> {
    let shape = nif
        .blocks
        .get_mut(shape_id)
        .ok_or_else(|| format!("shape block {shape_id} not found"))?;
    if shape.type_name == "BSSubIndexTriShape" {
        return Ok(());
    }
    if !SCHEMA.is_subtype_of(&shape.type_name, "BSTriShape") {
        return Err(format!(
            "block {shape_id} is {}, expected BSTriShape",
            shape.type_name
        ));
    }
    let num_tris = shape.get_field("Num Triangles").map_or(0, |v| v.as_usize()) as u64;
    let data_size = shape.get_field("Data Size").map_or(0, |v| v.as_usize());
    shape.type_name = "BSSubIndexTriShape".to_string();
    shape.original_bytes = None;
    shape.original_content_hash = None;
    if data_size > 0 {
        shape.set_field("Num Primitives", NifValue::UInt(num_tris));
        shape.set_field("Num Segments", NifValue::UInt(1));
        shape.set_field("Total Segments", NifValue::UInt(1));
        shape.set_field(
            "Segment",
            NifValue::Array(vec![structure([
                ("Start Index", NifValue::UInt(0)),
                ("Num Primitives", NifValue::UInt(num_tris)),
                ("Parent Array Index", NifValue::UInt(0xFFFF_FFFF)),
                ("Num Sub Segments", NifValue::UInt(0)),
                ("Sub Segment", NifValue::Array(Vec::new())),
            ])]),
        );
    }
    nif.rebuild_header();
    Ok(())
}

pub fn set_vertex_weights(
    nif: &mut NifFile,
    shape_id: usize,
    weights: &[[f32; 4]],
    bone_indices: &[[i32; 4]],
) -> Result<(), String> {
    if weights.len() != bone_indices.len() {
        return Err(format!(
            "weights ({}) and bone_indices ({}) must match",
            weights.len(),
            bone_indices.len()
        ));
    }
    let shape = nif
        .blocks
        .get_mut(shape_id)
        .ok_or_else(|| format!("shape block {shape_id} not found"))?;
    if let Some(NifValue::Array(vertex_data)) = shape.get_field_mut("Vertex Data") {
        for ((vd, w), b) in vertex_data.iter_mut().zip(weights).zip(bone_indices) {
            if let NifValue::Struct(fields) = vd {
                fields.insert(
                    "Bone Weights".into(),
                    NifValue::Array(w.iter().map(|x| NifValue::Float(f64::from(*x))).collect()),
                );
                fields.insert(
                    "Bone Indices".into(),
                    NifValue::Array(b.iter().map(|x| NifValue::Int(i64::from(*x))).collect()),
                );
            }
        }
    }
    Ok(())
}
