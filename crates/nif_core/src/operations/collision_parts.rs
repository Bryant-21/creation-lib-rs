//! Per-part collision: identify parts by name, generate one shape per part and
//! combine them into a flat `bhkListShape`.

use super::OperationResult;
use super::access::{ref_list, string_field};
use super::collision::{
    DEFAULT_RADIUS, HAVOK_SCALE, auto_discover_shapes, build_hierarchy, collect_collision_subtree,
    create_box_shape, create_convex_shape, create_list_shape, extract_triangles, extract_vertices,
    find_collision_object, get_collision_layers,
};
use super::collision_shapes::{
    create_capsule_shape, create_cylinder_shape, create_optimized_collision, create_sphere_shape,
    pick_best_primitive,
};
use crate::model::{NifFile, NifValue};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartShape {
    Capsule,
    Cylinder,
    Sphere,
    Box,
    ConvexHull,
    Auto,
    Optimized,
}

impl PartShape {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Capsule => "capsule",
            Self::Cylinder => "cylinder",
            Self::Sphere => "sphere",
            Self::Box => "box",
            Self::ConvexHull => "convex_hull",
            Self::Auto => "auto",
            Self::Optimized => "optimized",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartMapping {
    pub pattern: String,
    pub shape_type: PartShape,
}

impl PartMapping {
    pub fn new(pattern: &str, shape_type: PartShape) -> Self {
        Self { pattern: pattern.into(), shape_type }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedPart {
    pub node_block_id: usize,
    pub node_name: String,
    pub matched_pattern: String,
    pub shape_type: PartShape,
    pub mesh_block_ids: Vec<usize>,
    pub vertex_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    Node,
    Shape,
}

pub fn weapon_presets() -> Vec<PartMapping> {
    vec![
        PartMapping::new("barrel", PartShape::Capsule),
        PartMapping::new("muzzle", PartShape::Cylinder),
        PartMapping::new("receiver", PartShape::Optimized),
        PartMapping::new("stock", PartShape::Capsule),
        PartMapping::new("grip", PartShape::ConvexHull),
        PartMapping::new("magazine", PartShape::Box),
        PartMapping::new("scope", PartShape::ConvexHull),
    ]
}

const MESH_TYPES: [&str; 3] = ["BSTriShape", "BSSubIndexTriShape", "BSMeshLODTriShape"];
const NODE_TYPES: [&str; 3] = ["NiNode", "BSFadeNode", "BSLeafAnimNode"];

fn match_pattern<'a>(name: &str, mappings: &'a [PartMapping]) -> Option<&'a PartMapping> {
    let name = name.to_lowercase();
    mappings.iter().find(|m| name.contains(&m.pattern.to_lowercase()))
}

pub fn identify_parts(
    nif: &NifFile,
    root_id: usize,
    mappings: &[PartMapping],
    group_by: GroupBy,
) -> Vec<DetectedPart> {
    let mut parts = Vec::new();
    match group_by {
        GroupBy::Node => scan_nodes(nif, root_id, mappings, &mut parts),
        GroupBy::Shape => scan_shapes(nif, root_id, mappings, &mut parts),
    }
    parts
}

fn scan_nodes(nif: &NifFile, node_id: usize, mappings: &[PartMapping], parts: &mut Vec<DetectedPart>) {
    let Some(node) = nif.get_block(node_id) else {
        return;
    };
    let name = string_field(node, "Name");
    if let Some(mapping) = match_pattern(&name, mappings)
        && NODE_TYPES.contains(&node.type_name.as_str())
    {
        let mesh_ids = auto_discover_shapes(nif, node_id, true);
        if !mesh_ids.is_empty() {
            let vertex_count = mesh_ids
                .iter()
                .filter_map(|id| extract_vertices(nif, *id))
                .map(|v| v.len())
                .sum();
            parts.push(DetectedPart {
                node_block_id: node_id,
                node_name: name,
                matched_pattern: mapping.pattern.clone(),
                shape_type: mapping.shape_type,
                mesh_block_ids: mesh_ids,
                vertex_count,
            });
        }
    }
    for child in ref_list(node.get_field("Children")) {
        if child < 0 {
            continue;
        }
        if nif.get_block(child as usize).is_some_and(|c| NODE_TYPES.contains(&c.type_name.as_str())) {
            scan_nodes(nif, child as usize, mappings, parts);
        }
    }
}

fn scan_shapes(nif: &NifFile, node_id: usize, mappings: &[PartMapping], parts: &mut Vec<DetectedPart>) {
    let Some(node) = nif.get_block(node_id) else {
        return;
    };
    for child_ref in ref_list(node.get_field("Children")) {
        if child_ref < 0 {
            continue;
        }
        let id = child_ref as usize;
        let Some(child) = nif.get_block(id) else {
            continue;
        };
        if MESH_TYPES.contains(&child.type_name.as_str()) {
            let name = string_field(child, "Name");
            if let Some(mapping) = match_pattern(&name, mappings) {
                parts.push(DetectedPart {
                    node_block_id: id,
                    node_name: name,
                    matched_pattern: mapping.pattern.clone(),
                    shape_type: mapping.shape_type,
                    mesh_block_ids: vec![id],
                    vertex_count: extract_vertices(nif, id).map_or(0, |v| v.len()),
                });
            }
        } else if NODE_TYPES.contains(&child.type_name.as_str()) {
            scan_shapes(nif, id, mappings, parts);
        }
    }
}

fn create_shape_for_part(nif: &mut NifFile, part: &DetectedPart, radius: f64) -> Vec<usize> {
    let combined: Vec<[f32; 3]> = part
        .mesh_block_ids
        .iter()
        .filter_map(|id| extract_vertices(nif, *id))
        .filter(|v| v.len() >= 3)
        .flatten()
        .collect();
    if combined.is_empty() {
        return Vec::new();
    }
    match part.shape_type {
        PartShape::Capsule => create_capsule_shape(nif, &combined, HAVOK_SCALE).into_iter().collect(),
        PartShape::Cylinder => create_cylinder_shape(nif, &combined, radius, HAVOK_SCALE).into_iter().collect(),
        PartShape::Sphere => create_sphere_shape(nif, &combined, radius, HAVOK_SCALE)
            .map(|(transform, _)| transform)
            .into_iter()
            .collect(),
        PartShape::Box => create_box_shape(nif, &combined, radius, HAVOK_SCALE)
            .map(|(transform, _)| transform)
            .into_iter()
            .collect(),
        PartShape::ConvexHull => create_convex_shape(nif, &combined, radius, HAVOK_SCALE).into_iter().collect(),
        PartShape::Auto => pick_best_primitive(nif, &combined, radius).into_iter().collect(),
        PartShape::Optimized => {
            let mut all_tris: Vec<[i32; 3]> = Vec::new();
            let mut offset = 0i32;
            for id in &part.mesh_block_ids {
                match (extract_triangles(nif, *id), extract_vertices(nif, *id)) {
                    (Some(tris), Some(verts)) => {
                        all_tris.extend(tris.iter().map(|t| t.map(|i| i + offset)));
                        offset += verts.len() as i32;
                    }
                    (None, Some(verts)) => offset += verts.len() as i32,
                    _ => {}
                }
            }
            let tris = (!all_tris.is_empty()).then_some(all_tris);
            create_optimized_collision(nif, &combined, tris.as_deref(), radius)
        }
    }
}

#[derive(Debug, Clone)]
pub struct PerPartParams<'a> {
    pub layer: &'a str,
    pub mass: f64,
    pub friction: f64,
    pub restitution: f64,
    pub radius: f64,
    pub replace: bool,
}

impl Default for PerPartParams<'_> {
    fn default() -> Self {
        Self {
            layer: "STATIC",
            mass: 0.0,
            friction: 0.5,
            restitution: 0.4,
            radius: DEFAULT_RADIUS,
            replace: true,
        }
    }
}

pub fn generate_per_part_collision(
    nif: &mut NifFile,
    root_id: usize,
    parts: &[DetectedPart],
    params: &PerPartParams,
) -> OperationResult {
    if parts.is_empty() {
        return OperationResult::fail("No parts provided for collision generation");
    }
    if nif.get_block(root_id).is_none() {
        return OperationResult::fail(format!("Root node {root_id} not found"));
    }
    if params.replace
        && let Some(existing) = find_collision_object(nif, root_id)
    {
        let subtree = collect_collision_subtree(nif, existing);
        nif.blocks[root_id].set_field("Collision Object", NifValue::Ref(-1));
        nif.remove_blocks(&subtree);
    }

    let mut all_shape_ids = Vec::new();
    let mut descriptions = Vec::new();
    for part in parts {
        let ids = create_shape_for_part(nif, part, params.radius);
        if !ids.is_empty() {
            all_shape_ids.extend(&ids);
            descriptions.push(format!(
                "{}({})={}",
                part.node_name,
                part.matched_pattern,
                part.shape_type.as_str()
            ));
        }
    }
    if all_shape_ids.is_empty() {
        return OperationResult::fail("Failed to create any collision shapes for parts");
    }
    let mut created = all_shape_ids.clone();
    let top_shape = if all_shape_ids.len() == 1 {
        all_shape_ids[0]
    } else {
        let Some(list) = create_list_shape(nif, &all_shape_ids) else {
            return OperationResult::fail("Failed to create bhkListShape");
        };
        created.push(list);
        list
    };
    let Some((collision_id, rigid_body_id)) = build_hierarchy(
        nif,
        root_id,
        top_shape,
        params.layer,
        params.mass,
        params.friction,
        params.restitution,
        get_collision_layers(None),
    ) else {
        return OperationResult::fail("Failed to build collision hierarchy");
    };
    created.extend([collision_id, rigid_body_id]);
    OperationResult::ok(
        format!(
            "Generated per-part collision: {} (layer={})",
            descriptions.join(", "),
            params.layer
        ),
        created,
    )
}
