use super::aabb_tree::{
    Aabb, CODEC32_MAX_LEAVES, build_aabb_tree_nodes, codec32_counts_fit, leaf_node_indices,
};
use super::compressed_mesh::{
    BuildOptions, FixupBuilder, PF_COMPOUND_MESH_CLASS_ENTRIES, PF_COMPOUND_POLY_CLASS_ENTRIES,
    build_body_cinfo, build_body_props_with_raw, build_classnames, build_file_header,
    build_section_header, generate_compressed_mesh, hkarray, write_compressed_mesh_shape,
};
use super::polytope::SourcePolytopeShape;
/// Builds the bhkPhysicsSystem Binary Data blob for FO4 compound shapes, using the scaffolding from
/// `compressed_mesh.rs`.
use crate::error::HavokResult;

#[derive(Debug, Clone, PartialEq)]
pub enum CompoundChildKind {
    Polytope { vertices: Vec<[f32; 3]> },
    SourcePolytope { shape: SourcePolytopeShape },
    CompressedMesh {
        vertices: Vec<[f32; 3]>,
        triangles: Vec<[u32; 3]>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompoundChild {
    /// Row-major 4x4 local-to-compound transform.
    pub transform: [[f32; 4]; 4],
    pub kind: CompoundChildKind,
}

impl CompoundChild {
    pub fn identity_transform() -> [[f32; 4]; 4] {
        [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ]
    }
}

const COMPOUND_FLAGS: u8 = 0x04;
const COMPOUND_DISPATCH: u8 = 0x02;

// hknpShapeInstance::FlagsEnum bits, stored by `hkVector4::setInt24W(flags)` as float bits 0x3F000000 | flags.
pub const SHAPE_INST_HAS_TRANSLATION: u32 = 1 << 1;
pub const SHAPE_INST_HAS_ROTATION: u32 = 1 << 2;
pub const SHAPE_INST_HAS_SCALE: u32 = 1 << 3;
pub const SHAPE_INST_DEPRECATED: u32 = 1 << 4;
pub const SHAPE_INST_SCALE_SURFACE: u32 = 1 << 5;
pub const SHAPE_INST_IS_ENABLED: u32 = 1 << 6;

pub fn pack_inst_row_w(flags: u32) -> u32 {
    0x3F00_0000 | (flags & 0x00FF_FFFF)
}

const COMPRESSED_MESH_INSTANCE_SIZE: usize = 0x90;

// Instance struct is 122 bytes, padded to 128.
const INST_STRIDE: usize = 0x80;
const SHAPE_INSTANCE_MAX_COUNT: usize = 32_767;

const COMPOUND_HDR_SIZE: usize = 0xd0;

fn build_shape_instance(
    transform: &[[f32; 4]; 4],
    tree_node_idx: usize,
    child_shape_size: usize,
) -> Vec<u8> {
    let mut buf = vec![0u8; INST_STRIDE];

    // hkTransform: 3 basis columns then a translation column. column0.w = flags, column1.w = 0, column2.w = child shape
    // size, column3.w = tree node. tree_node_idx uses the full 24-bit field (hknpShapeInstance::setLeafIndex), so
    // compounds with more than 255 sub-shapes are not corrupted.
    let row3_w: u32 = 0x3F00_0000 | (tree_node_idx as u32 & 0x00FF_FFFF);
    let row2_w: u32 = 0x3F00_0000 | (child_shape_size as u32 & 0x00FF_FFFF);
    let has_translation = (0..3).any(|row| transform[row][3].abs() > 1.0e-6);
    let has_rotation = (0..3).any(|row| {
        (0..3).any(|column| {
            let identity = if row == column { 1.0 } else { 0.0 };
            (transform[row][column] - identity).abs() > 1.0e-6
        })
    });
    let mut flags = SHAPE_INST_IS_ENABLED;
    if has_translation {
        flags |= SHAPE_INST_HAS_TRANSLATION;
    }
    if has_rotation {
        flags |= SHAPE_INST_HAS_ROTATION;
    }
    let row0_w = pack_inst_row_w(flags);

    for column in 0..4 {
        let base = column * 16;
        let xyz = if column < 3 {
            [
                transform[0][column],
                transform[1][column],
                transform[2][column],
            ]
        } else {
            [transform[0][3], transform[1][3], transform[2][3]]
        };
        buf[base..base + 4].copy_from_slice(&xyz[0].to_le_bytes());
        buf[base + 4..base + 8].copy_from_slice(&xyz[1].to_le_bytes());
        buf[base + 8..base + 12].copy_from_slice(&xyz[2].to_le_bytes());
        let w: u32 = match column {
            0 => row0_w,
            1 => 0,
            2 => row2_w,
            3 => row3_w,
            _ => 0,
        };
        buf[base + 12..base + 16].copy_from_slice(&w.to_le_bytes());
    }

    // Scale = (1,1,1,1) at +0x40
    buf[0x40..0x44].copy_from_slice(&1.0f32.to_le_bytes());
    buf[0x44..0x48].copy_from_slice(&1.0f32.to_le_bytes());
    buf[0x48..0x4c].copy_from_slice(&1.0f32.to_le_bytes());
    buf[0x4c..0x50].copy_from_slice(&1.0f32.to_le_bytes());

    // shape* ptr = 0 at +0x50 (global fixup fills it)
    // shapeTag = 0xffff at +0x58, destructionTag = 0xffff at +0x5a
    buf[0x58] = 0xff;
    buf[0x59] = 0xff;
    buf[0x5a] = 0xff;
    buf[0x5b] = 0xff;

    // Allocated slots start with m_isEmpty = 0 and m_nextEmptyElement = 0; only setEmpty() writes a next-free id.
    buf[0x5C] = 0;
    buf[0x60..0x64].copy_from_slice(&0u32.to_le_bytes());

    buf
}

pub(super) fn transformed_vertices(vertices: &[[f32; 3]], transform: &[[f32; 4]; 4]) -> Vec<[f32; 3]> {
    vertices
        .iter()
        .map(|vertex| {
            [
                transform[0][0] * vertex[0]
                    + transform[0][1] * vertex[1]
                    + transform[0][2] * vertex[2]
                    + transform[0][3],
                transform[1][0] * vertex[0]
                    + transform[1][1] * vertex[1]
                    + transform[1][2] * vertex[2]
                    + transform[1][3],
                transform[2][0] * vertex[0]
                    + transform[2][1] * vertex[1]
                    + transform[2][2] * vertex[2]
                    + transform[2][3],
            ]
        })
        .collect()
}

fn build_compound_shape_header(n_instances: usize, aabb: &Aabb, user_data: u64) -> Vec<u8> {
    let mut buf = vec![0u8; COMPOUND_HDR_SIZE];

    // +0x10: hknpShape base
    buf[0x10] = COMPOUND_FLAGS;
    buf[0x12] = compound_shape_key_bits(n_instances);
    buf[0x13] = COMPOUND_DISPATCH;
    buf[0x14..0x18].copy_from_slice(&0.0f32.to_le_bytes()); // convexRadius
    buf[0x18..0x20].copy_from_slice(&user_data.to_le_bytes());

    // +0x30: edgeWeldingMap (hknpSparseCompactMap<unsigned short>, empty)
    buf[0x30..0x34].copy_from_slice(&u32::MAX.to_le_bytes());
    buf[0x44..0x48].copy_from_slice(&0x8000_0000u32.to_le_bytes());
    buf[0x54..0x58].copy_from_slice(&0x8000_0000u32.to_le_bytes());

    // +0x58: hknpCompositeShape.shapeTagCodecInfo. Vanilla FO4 compounds use
    // UINT_MAX here; zero is not a valid "no codec" sentinel for these shapes.
    buf[0x58..0x5c].copy_from_slice(&u32::MAX.to_le_bytes());

    // +0x60: instances hkFreeListArray header (ptr=0, count=n, cap=n|0x80000000)
    let count = n_instances as u32;
    let cap = count | 0x8000_0000;
    buf[0x68..0x6c].copy_from_slice(&count.to_le_bytes());
    buf[0x6c..0x70].copy_from_slice(&cap.to_le_bytes());

    // +0x70: 0xffffffff sentinel
    buf[0x70..0x74].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());

    // +0x80: compound AABB
    buf[0x80..0x84].copy_from_slice(&aabb.min[0].to_le_bytes());
    buf[0x84..0x88].copy_from_slice(&aabb.min[1].to_le_bytes());
    buf[0x88..0x8c].copy_from_slice(&aabb.min[2].to_le_bytes());
    buf[0x90..0x94].copy_from_slice(&aabb.max[0].to_le_bytes());
    buf[0x94..0x98].copy_from_slice(&aabb.max[1].to_le_bytes());
    buf[0x98..0x9c].copy_from_slice(&aabb.max[2].to_le_bytes());

    // +0xa0: isMutable = 1
    buf[0xa0] = 1;

    // +0xc0: boundingVolumeData* ptr = 0 (global fixup added by caller)

    buf
}

fn compound_shape_key_bits(n_instances: usize) -> u8 {
    let count = n_instances.max(1) as u32;
    (u32::BITS - count.leading_zeros()) as u8
}

fn validate_compound_tree_counts(n_leaves: usize) -> HavokResult<()> {
    if n_leaves > SHAPE_INSTANCE_MAX_COUNT {
        return Err(crate::error::HavokError::InvalidInput(format!(
            "compound child count {n_leaves} exceeds hknpShapeInstanceId handle capacity {SHAPE_INSTANCE_MAX_COUNT}"
        )));
    }
    if !codec32_counts_fit(n_leaves) {
        return Err(crate::error::HavokError::InvalidInput(format!(
            "compound AABB tree for {n_leaves} leaves exceeds Codec32/DynamicStorage16 capacity of {CODEC32_MAX_LEAVES} leaves"
        )));
    }
    Ok(())
}

fn write_polytope_objects(
    vertices: &[[f32; 3]],
    mass: f32,
    user_data: u64,
    convex_radius: f32,
    name_offs: &std::collections::HashMap<String, usize>,
    fx: &mut FixupBuilder,
    data: &mut Vec<u8>,
) -> HavokResult<(usize, usize)> {
    // Quickhull, same as polytope.rs. Degenerate input (coplanar or too few vertices) returns an error so the NIF
    // conversion layer uses its visible/AABB fallback instead of serializing a broken hull.
    super::compressed_mesh::validate_vertices(vertices)?;
    let topo = crate::collision::hull::compute_hull_topology_robust(vertices)?;
    let (hull_verts, mut planes, mut faces, indices) =
        (topo.vertices, topo.planes, topo.faces, topo.indices);

    // Pad to hknpConvexPolytopeShape's minimum of 4 planes / 4 faces.
    while planes.len() < 4 && !planes.is_empty() {
        planes.push(planes[0]);
    }
    while faces.len() < 4 && !faces.is_empty() {
        faces.push(faces[0]);
    }

    // Delegates to the shared writer polytope.rs also uses. Compound children keep the per-child AABB mass solve: the
    // source mass distribution describes the whole body, so only single-shape bodies apply it.
    Ok(super::polytope::write_polytope_shape_object(
        &hull_verts,
        &planes,
        &faces,
        &indices,
        mass,
        None,
        None,
        false,
        convex_radius,
        user_data,
        name_offs,
        fx,
        data,
    ))
}

fn write_source_polytope_objects(
    shape: &SourcePolytopeShape,
    mass: f32,
    user_data: u64,
    name_offs: &std::collections::HashMap<String, usize>,
    fx: &mut FixupBuilder,
    data: &mut Vec<u8>,
) -> HavokResult<(usize, usize)> {
    shape.validate()?;
    Ok(super::polytope::write_polytope_shape_object(
        &shape.vertices,
        &shape.planes,
        &shape.faces,
        &shape.indices,
        mass,
        None,
        shape.mass_properties.as_ref(),
        true,
        shape.convex_radius,
        user_data,
        name_offs,
        fx,
        data,
    ))
}

fn build_compound_data_section(
    sub_shapes: &[CompoundChild],
    name_offs: &std::collections::HashMap<String, usize>,
    opts: &BuildOptions,
) -> HavokResult<(Vec<u8>, FixupBuilder)> {
    let n = sub_shapes.len();
    validate_compound_tree_counts(n)?;
    let all_polytope = sub_shapes.iter().all(|s| {
        matches!(
            s.kind,
            CompoundChildKind::Polytope { .. } | CompoundChildKind::SourcePolytope { .. }
        )
    });
    let all_mesh = sub_shapes
        .iter()
        .all(|s| matches!(s.kind, CompoundChildKind::CompressedMesh { .. }));

    if !all_polytope && !all_mesh {
        return Err(crate::error::HavokError::InvalidInput(
            "Mixed-kind compound shapes not supported".to_string(),
        ));
    }

    let mut fx = FixupBuilder::new();
    let mut data: Vec<u8> = Vec::new();

    let psd_rel = data.len();
    if let Some(off) = name_offs.get("hknpPhysicsSystemData") {
        fx.add_virtual(psd_rel, 0, *off);
    }

    let mut arr_off = |count: usize| -> usize {
        let off = data.len();
        data.extend_from_slice(&hkarray(count));
        off
    };

    let _arr00 = arr_off(0); // materials (empty)
    let arr10 = arr_off(1); // body_props
    let _arr20 = arr_off(0); // motionProperties (empty)
    let _arr30 = arr_off(0); // motionCinfos (empty)
    let arr40 = arr_off(1); // bodyCinfos
    let _arr50 = arr_off(0); // constraintCinfos (empty)
    let arr60 = arr_off(1); // shapeEntries
    data.extend_from_slice(&[0u8; 16]); // +0x70 pad
    debug_assert_eq!(data.len(), psd_rel + 0x80);

    let body_props_rel = data.len();
    data.extend_from_slice(&build_body_props_with_raw(
        opts.friction,
        opts.restitution,
        opts.body_props_raw.as_ref(),
    ));
    fx.add_local(arr10, body_props_rel);

    let body_cinfo_rel = data.len();
    data.extend_from_slice(&build_body_cinfo(opts.layer));
    fx.add_local(arr40, body_cinfo_rel);

    let shape_entry_rel = data.len();
    data.extend_from_slice(&[0u8; 16]);
    fx.add_local(arr60, shape_entry_rel);

    let compound_shape_rel = data.len();
    data.resize(compound_shape_rel + COMPOUND_HDR_SIZE, 0);

    if let Some(off) = name_offs.get("hknpDynamicCompoundShape") {
        fx.add_virtual(compound_shape_rel, 0, *off);
    }
    fx.add_global(body_cinfo_rel, 2, compound_shape_rel);
    fx.add_global(shape_entry_rel, 2, compound_shape_rel);

    let instances_rel = data.len();
    fx.add_local(compound_shape_rel + 0x60, instances_rel);
    data.resize(instances_rel + n * INST_STRIDE, 0);

    let bvd_ptr_rel = compound_shape_rel + 0xc0;

    // Each child gets an equal share of the body mass, keeping the parent's m_inverse_mass = 1/M; no parallel-axis
    // aggregation.
    let n_children = sub_shapes.len().max(1) as f32;
    let per_child_mass = if opts.mass > 0.0 {
        opts.mass / n_children
    } else {
        0.0
    };
    let child_user_data = opts.user_data.unwrap_or(0);
    let child_convex_radius = opts.convex_radius;
    let mut leaf_aabbs = Vec::with_capacity(n);
    let mut shapes = Vec::with_capacity(n);
    for (i, child) in sub_shapes.iter().enumerate() {
        let poly_bounds = |vertices: &[[f32; 3]], radius: f32| {
            Aabb::from_vertices(&transformed_vertices(vertices, &child.transform))
                .map(|aabb| aabb.expanded(radius))
                .ok_or_else(|| {
                    crate::error::HavokError::InvalidInput(format!(
                        "sub-shape {i} has no vertices (EmptySubShape)"
                    ))
                })
        };
        let (shape_rel, shape_size, bounds) = match &child.kind {
            CompoundChildKind::Polytope { vertices } => {
                let bounds = poly_bounds(vertices, child_convex_radius)?;
                let (sr, refprop_rel) = write_polytope_objects(
                    vertices,
                    per_child_mass,
                    child_user_data,
                    child_convex_radius,
                    name_offs,
                    &mut fx,
                    &mut data,
                )?;
                (sr, refprop_rel - sr, bounds)
            }
            CompoundChildKind::SourcePolytope { shape } => {
                let bounds = poly_bounds(&shape.vertices, shape.convex_radius)?;
                let material = if opts.mass > 0.0 {
                    shape.material_crc.map(u64::from).unwrap_or(child_user_data)
                } else {
                    child_user_data
                };
                let (sr, refprop_rel) = write_source_polytope_objects(
                    shape,
                    per_child_mass,
                    material,
                    name_offs,
                    &mut fx,
                    &mut data,
                )?;
                (sr, refprop_rel - sr, bounds)
            }
            CompoundChildKind::CompressedMesh {
                vertices,
                triangles,
            } => {
                let generated = generate_compressed_mesh(vertices, triangles)?;
                let input = generated.as_packfile_input();
                // Rotating the encoded domain keeps even rounded vertices inside the compound tree.
                let aabb = input.object_aabb;
                let corners: [[f32; 3]; 8] = std::array::from_fn(|i| {
                    std::array::from_fn(|axis| {
                        if i & (1 << axis) == 0 {
                            aabb.min[axis]
                        } else {
                            aabb.max[axis]
                        }
                    })
                });
                let bounds = Aabb::from_vertices(&transformed_vertices(&corners, &child.transform))
                    .expect("eight box corners");
                let sr =
                    write_compressed_mesh_shape(input, None, &[], name_offs, &mut fx, &mut data)?;
                (sr, COMPRESSED_MESH_INSTANCE_SIZE, bounds)
            }
        };
        if shape_size > 0x00ff_ffff {
            return Err(crate::error::HavokError::InvalidInput(format!(
                "compound child shape size {shape_size} exceeds hknpShapeInstance int24 capacity"
            )));
        }
        shapes.push((shape_rel, shape_size));
        leaf_aabbs.push(bounds);
    }

    let compound_aabb = leaf_aabbs
        .iter()
        .copied()
        .reduce(|a, b| a.merged(&b))
        .unwrap();
    let header = build_compound_shape_header(n, &compound_aabb, child_user_data);
    data[compound_shape_rel..instances_rel].copy_from_slice(&header);
    let node_indices = leaf_node_indices(&leaf_aabbs);
    for (i, child) in sub_shapes.iter().enumerate() {
        let inst_rel = instances_rel + i * INST_STRIDE;
        let (shape_rel, shape_size) = shapes[i];
        let instance = build_shape_instance(&child.transform, node_indices[i], shape_size);
        data[inst_rel..inst_rel + INST_STRIDE].copy_from_slice(&instance);
        fx.add_global(inst_rel + 0x50, 2, shape_rel);
    }

    while data.len() % 16 != 0 {
        data.push(0);
    }
    let bvd_rel = data.len();
    if let Some(off) = name_offs.get("hknpDynamicCompoundShapeData") {
        fx.add_virtual(bvd_rel, 0, *off);
    }
    fx.add_global(bvd_ptr_rel, 2, bvd_rel);

    data.extend_from_slice(&[0u8; 16]);

    let nodes_bytes = build_aabb_tree_nodes(&leaf_aabbs);
    let num_nodes = nodes_bytes.len() / 32;
    let first_free = if n == 0 { 0 } else { num_nodes - 1 };

    let arr_tree_off = data.len();
    data.extend_from_slice(&hkarray(num_nodes));

    // hknpDynamicCompoundShapeTree offsets: nodes +0x00, firstFree u16 +0x10, numLeaves u32 +0x18, path u32 +0x1c, root
    // u16
    // +0x20.
    data.extend_from_slice(&(first_free as u16).to_le_bytes());
    data.extend_from_slice(&[0u8; 6]);
    data.extend_from_slice(&(n as u32).to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes()); // path
    let root = if n == 0 { 0 } else { 1 };
    data.extend_from_slice(&(root as u16).to_le_bytes());
    data.extend_from_slice(&[0u8; 14]); // pad to 0x30

    let nodes_data_rel = data.len();
    data.extend_from_slice(&nodes_bytes);

    fx.add_local(arr_tree_off, nodes_data_rel);

    while data.len() % 16 != 0 {
        data.push(0);
    }

    Ok((data, fx))
}

/// All sub-shapes must be the same kind (all polytope or all compressed mesh).
pub fn build_fo4_compound_collision(
    sub_shapes: &[CompoundChild],
    opts: &BuildOptions,
) -> HavokResult<Vec<u8>> {
    if sub_shapes.is_empty() {
        return Err(crate::error::HavokError::InvalidInput(
            "at least one sub-shape required".to_string(),
        ));
    }
    validate_compound_tree_counts(sub_shapes.len())?;

    let all_polytope = sub_shapes.iter().all(|s| {
        matches!(
            s.kind,
            CompoundChildKind::Polytope { .. } | CompoundChildKind::SourcePolytope { .. }
        )
    });
    let all_mesh = sub_shapes
        .iter()
        .all(|s| matches!(s.kind, CompoundChildKind::CompressedMesh { .. }));

    if !all_polytope && !all_mesh {
        return Err(crate::error::HavokError::InvalidInput(
            "Mixed-kind compound shapes not supported".to_string(),
        ));
    }

    let class_entries = if all_polytope {
        PF_COMPOUND_POLY_CLASS_ENTRIES
    } else {
        PF_COMPOUND_MESH_CLASS_ENTRIES
    };

    let (cn_data, name_offs) = build_classnames(class_entries);
    let cn_name_off = *name_offs
        .get("hknpPhysicsSystemData")
        .expect("hknpPhysicsSystemData must be present");

    let (obj_data, fx) = build_compound_data_section(sub_shapes, &name_offs, opts)?;

    let local_tbl = fx.build_local_table();
    let global_tbl = fx.build_global_table();
    let virt_tbl = fx.build_virtual_table();

    let mut data_section = obj_data;
    data_section.extend_from_slice(&local_tbl);
    data_section.extend_from_slice(&global_tbl);
    data_section.extend_from_slice(&virt_tbl);

    let cn_start = 0x100usize;
    let cn_end = cn_start + cn_data.len();
    let data_start = cn_end;
    let obj_data_len = data_section.len() - local_tbl.len() - global_tbl.len() - virt_tbl.len();
    let local_fix_abs = data_start + obj_data_len;
    let global_fix_abs = local_fix_abs + local_tbl.len();
    let virt_fix_abs = global_fix_abs + global_tbl.len();
    let data_end = virt_fix_abs + virt_tbl.len();

    let hdr = build_file_header(cn_name_off);
    let shdr0 = build_section_header(
        "__classnames__",
        cn_start,
        cn_start + cn_data.len(),
        cn_start + cn_data.len(),
        cn_start + cn_data.len(),
        cn_start + cn_data.len(),
    );
    let shdr1 = build_section_header("__types__", cn_end, cn_end, cn_end, cn_end, cn_end);
    let shdr2 = build_section_header(
        "__data__",
        data_start,
        local_fix_abs,
        global_fix_abs,
        virt_fix_abs,
        data_end,
    );

    let mut out = hdr;
    out.extend_from_slice(&shdr0);
    out.extend_from_slice(&shdr1);
    out.extend_from_slice(&shdr2);
    out.extend_from_slice(&cn_data);
    out.extend_from_slice(&data_section);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> [[f32; 4]; 4] {
        CompoundChild::identity_transform()
    }

    fn tetra_child(x: f32) -> CompoundChild {
        CompoundChild {
            transform: identity(),
            kind: CompoundChildKind::Polytope {
                vertices: vec![
                    [x, 0.0, 0.0],
                    [x + 1.0, 0.0, 0.0],
                    [x, 1.0, 0.0],
                    [x, 0.0, 1.0],
                ],
            },
        }
    }

    fn source_tetrahedron() -> SourcePolytopeShape {
        SourcePolytopeShape {
            material_crc: None,
            vertices: vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [0.0, 1.0, 0.0],
                [0.0, 0.0, 1.0],
            ],
            planes: vec![
                [0.0, 0.0, -1.0, 0.0],
                [0.0, -1.0, 0.0, 0.0],
                [-1.0, 0.0, 0.0, 0.0],
                [0.57735026, 0.57735026, 0.57735026, -0.57735026],
            ],
            faces: vec![(0, 3, 1), (3, 3, 31), (6, 3, 59), (9, 3, 127)],
            indices: vec![0, 2, 1, 0, 1, 3, 0, 3, 2, 1, 2, 3],
            convex_radius: 0.01,
            mass_properties: None,
        }
    }

    fn write_source(shape: &SourcePolytopeShape) -> (Vec<u8>, usize, usize) {
        let mut data = Vec::new();
        let mut fixups = FixupBuilder::new();
        let (shape_rel, refprop_rel) = write_source_polytope_objects(
            shape,
            0.0,
            0,
            &std::collections::HashMap::new(),
            &mut fixups,
            &mut data,
        )
        .expect("write source polytope");
        (data, shape_rel, refprop_rel)
    }

    fn source_compound_data(transform: [[f32; 4]; 4]) -> Vec<u8> {
        let children = vec![CompoundChild {
            transform,
            kind: CompoundChildKind::SourcePolytope {
                shape: source_tetrahedron(),
            },
        }];
        build_compound_data_section(
            &children,
            &std::collections::HashMap::new(),
            &BuildOptions::default(),
        )
        .expect("build source compound")
        .0
    }

    const COMPOUND_SHAPE_REL: usize = 0x80 + 0x50 + 0x60 + 0x10;

    fn f32_at(bytes: &[u8], offset: usize) -> f32 {
        f32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    #[test]
    fn shape_instance_layout() {
        // The leaf index uses all 24 bits: 299 must not truncate to 43.
        for index in [0x000123_AB, 299] {
            let row3_w = u32_at(&build_shape_instance(&identity(), index, 0), 0x3C);
            assert_eq!(row3_w >> 24, 0x3F);
            assert_eq!(row3_w & 0x00FF_FFFF, index as u32);
        }
        assert_eq!(
            u32_at(&build_shape_instance(&identity(), 1, 0x190), 0x2C),
            0x3f00_0190,
            "row2.w carries the child shape size"
        );

        let transform = [
            [0.0, -1.0, 0.0, 5.0],
            [1.0, 0.0, 0.0, 6.0],
            [0.0, 0.0, 1.0, 7.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let bytes = build_shape_instance(&transform, 1, 0x190);
        let row = |offset: usize| {
            [
                f32_at(&bytes, offset),
                f32_at(&bytes, offset + 4),
                f32_at(&bytes, offset + 8),
            ]
        };
        assert_eq!(row(0x00), [0.0, 1.0, 0.0], "column-major");
        assert_eq!(row(0x10), [-1.0, 0.0, 0.0]);
        assert_eq!(row(0x20), [0.0, 0.0, 1.0]);
        assert_eq!(row(0x30), [5.0, 6.0, 7.0]);
        assert_eq!(
            u32_at(&bytes, 0x0c) & 0x00ff_ffff,
            SHAPE_INST_IS_ENABLED | SHAPE_INST_HAS_TRANSLATION | SHAPE_INST_HAS_ROTATION
        );

        let allocated = build_shape_instance(&identity(), 0, 0);
        assert_eq!(allocated[0x5C], 0, "m_isEmpty");
        assert_eq!(u32_at(&allocated, 0x60), 0, "m_nextEmptyElement");
    }

    #[test]
    fn dynamic_compound_retains_each_authored_surface_material() {
        let root_material = 0x1DD9_C611;
        let glass_material = 0xDEE9_4842;
        let children = [root_material, glass_material].map(|crc| {
            let mut shape = source_tetrahedron();
            shape.material_crc = Some(crc);
            CompoundChild {
                transform: identity(),
                kind: CompoundChildKind::SourcePolytope { shape },
            }
        });
        let opts = BuildOptions { mass: 40.0, user_data: Some(root_material.into()), ..Default::default() };
        let blob = build_fo4_compound_collision(&children, &opts).unwrap();
        let file = crate::hkx::model::HkxFile::read(&blob).unwrap();
        let materials: Vec<_> = file.objects().iter()
            .filter(|object| object.class_name == "hknpConvexPolytopeShape")
            .map(|object| &object.members.iter().find(|m| m.name == "userData").unwrap().value)
            .collect();
        use crate::hkx::types::HkxValue;
        assert_eq!(materials, [&HkxValue::U64(root_material.into()), &HkxValue::U64(glass_material.into())]);
    }

    #[test]
    fn compound_shape_header_matches_vanilla() {
        let aabb = Aabb {
            min: [-1.0; 3],
            max: [1.0; 3],
        };
        for (count, expected_bits) in [(2, 2), (3, 2), (4, 3), (6, 3), (8, 4), (11, 4)] {
            let buf = build_compound_shape_header(count, &aabb, 0);
            assert_eq!(buf[0x12], expected_bits, "numShapeKeyBits for {count}");
            assert_eq!(buf[0x13], COMPOUND_DISPATCH, "dispatchType");
        }

        let buf = build_compound_shape_header(6, &aabb, 0);
        assert_eq!(u32_at(&buf, 0x30), u32::MAX, "secondaryKeyMask");
        assert_eq!(u32_at(&buf, 0x34), 0, "sencondaryKeyBits");
        assert!(buf[0x38..0x40].iter().all(|&byte| byte == 0));
        assert_eq!(u32_at(&buf, 0x40), 0, "primaryKeyToIndex size");
        assert_eq!(
            u32_at(&buf, 0x44),
            0x8000_0000,
            "primaryKeyToIndex capacity"
        );
        assert!(buf[0x48..0x50].iter().all(|&byte| byte == 0));
        assert_eq!(u32_at(&buf, 0x50), 0, "valueAndSecondaryKeys size");
        assert_eq!(
            u32_at(&buf, 0x54),
            0x8000_0000,
            "valueAndSecondaryKeys capacity"
        );
        assert_eq!(u32_at(&buf, 0x58), u32::MAX, "shapeTagCodecInfo");
        assert_eq!(
            u32_at(&buf, 0x70),
            0xFFFF_FFFF,
            "instances m_firstFree = -1"
        );
    }

    #[test]
    fn source_polytope_child_preserves_source_data() {
        let shape = source_tetrahedron();
        let (data, shape_rel, refprop_rel) = write_source(&shape);
        let face_count =
            u16::from_le_bytes(data[shape_rel + 0x44..shape_rel + 0x46].try_into().unwrap());
        let face_rel =
            u16::from_le_bytes(data[shape_rel + 0x46..shape_rel + 0x48].try_into().unwrap());
        let faces_abs = shape_rel + 0x44 + usize::from(face_rel);
        let half_angles: Vec<u8> = (0..usize::from(face_count))
            .map(|index| data[faces_abs + index * 4 + 3])
            .collect();
        assert_eq!(
            half_angles,
            shape.faces.iter().map(|f| f.2).collect::<Vec<_>>()
        );

        let packed_size = u32_at(
            &source_compound_data(identity()),
            COMPOUND_SHAPE_REL + COMPOUND_HDR_SIZE + 0x2c,
        );
        assert_eq!(packed_size & 0x00ff_ffff, (refprop_rel - shape_rel) as u32);

        let mut with_mass = source_tetrahedron();
        with_mass.mass_properties = Some(
            crate::collision::mass_properties::CompressedMassProperties {
                center_of_mass: [23241, 0, 0, 8832],
                inertia: [29172, 11849, 30893, 11136],
                major_axis_space: [-32768, -32768, -32768, -2768],
                mass: 0.038964,
                volume: 0.038964,
            },
        );
        let (data, _, refprop_rel) = write_source(&with_mass);
        // hknpShapeMassProperties follows the 0x20-byte hkRefCountedProperties.
        let mp = refprop_rel + 0x20;
        let i16x4 = |offset: usize| -> [i16; 4] {
            std::array::from_fn(|i| {
                i16::from_le_bytes(data[offset + i * 2..offset + i * 2 + 2].try_into().unwrap())
            })
        };
        assert_eq!(i16x4(mp + 0x10), [23241, 0, 0, 8832]);
        assert_eq!(i16x4(mp + 0x18), [29172, 11849, 30893, 11136]);
        assert_eq!(i16x4(mp + 0x20), [-32768, -32768, -32768, -2768]);
        assert_eq!(f32_at(&data, mp + 0x28), 0.038964);
        assert_eq!(f32_at(&data, mp + 0x2C), 0.038964);
    }

    #[test]
    fn dynamic_compound_tree_metadata_and_instance_capacity() {
        let children = vec![tetra_child(0.0), tetra_child(2.0)];
        let (data, _) = build_compound_data_section(
            &children,
            &std::collections::HashMap::new(),
            &BuildOptions::default(),
        )
        .unwrap();
        let leaf_aabbs: Vec<Aabb> = children
            .iter()
            .map(|child| match &child.kind {
                CompoundChildKind::Polytope { vertices } => Aabb::from_vertices(vertices)
                    .unwrap()
                    .expanded(BuildOptions::default().convex_radius),
                _ => unreachable!(),
            })
            .collect();
        let nodes_bytes = build_aabb_tree_nodes(&leaf_aabbs);
        let nodes_rel = data
            .windows(nodes_bytes.len())
            .rposition(|window| window == nodes_bytes)
            .expect("serialized tree nodes should be present");
        let tree_rel = nodes_rel - 0x30;

        let u16_at =
            |offset: usize| u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap());
        assert_eq!(
            u16_at(tree_rel + 0x10),
            4,
            "firstFree is the spare free-list node"
        );
        assert!(
            data[tree_rel + 0x12..tree_rel + 0x18]
                .iter()
                .all(|&b| b == 0)
        );
        assert_eq!(u32_at(&data, tree_rel + 0x18), 2, "numLeaves");
        assert_eq!(u32_at(&data, tree_rel + 0x1c), 0, "path");
        assert_eq!(u16_at(tree_rel + 0x20), 1, "root");
        assert!(
            data[tree_rel + 0x22..tree_rel + 0x30]
                .iter()
                .all(|&b| b == 0)
        );

        let too_many = (0..=SHAPE_INSTANCE_MAX_COUNT)
            .map(|_| CompoundChild {
                transform: identity(),
                kind: CompoundChildKind::Polytope {
                    vertices: Vec::new(),
                },
            })
            .collect::<Vec<_>>();
        let err = build_fo4_compound_collision(&too_many, &BuildOptions::default()).unwrap_err();
        assert!(
            matches!(err, crate::error::HavokError::InvalidInput(ref message) if message.contains("hknpShapeInstanceId handle capacity")),
            "unexpected error: {err}"
        );
    }
}
