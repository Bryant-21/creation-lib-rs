//! Collision operations: generate, remove and convert collision shapes.
//! Starfield uses a Havok 2019 TAG0 blob; FO4 and FO76 use Havok 2014.1.0 packfile blobs wrapped in `bhkNPCollisionObject` +
//! `bhkPhysicsSystem`; the legacy `bhkRigidBody` + shape chain is for Skyrim and the Gamebryo games.
//! Vertex arithmetic keeps `f32` arrays and `f64` scalars so the generated blobs are bit-identical.

use std::collections::{HashMap, HashSet};

use havok_native::api as havok;
use mk_core::game_profiles::GameProfile;

use super::OperationResult;
use super::access::{array, field, ref_id, ref_list, rotation_rows, structure, vec3_lenient, vec3_value, vec4_value};
use super::collision_materials::{CollisionMaterial, resolve_collision_material};
use super::collision_mesh::{
    ExtractedMesh, RADIUS_OBLIVION, RADIUS_SKYRIM, create_compressed_mesh_shape, create_mopp_shape,
    extract_compressed_mesh, extract_mopp_geometry,
};
use super::collision_shapes::{
    create_capsule_shape, create_cylinder_shape, create_sphere_shape, pick_best_primitive,
    translation_transform,
};
use crate::model::{NifBlock, NifFile, NifValue};

/// NIF units per Havok unit for bhk collision in Skyrim SE, FO4 and FO76.
pub const HAVOK_SCALE: f64 = 69.99125;
pub const DEFAULT_RADIUS: f64 = 0.05;
pub const SIMPLIFIED_CONVEX_FIT_MAX_POINTS: usize = 32;
pub const COMPRESSED_MESH_MAX_VERTICES: usize = 255;
pub const COMPRESSED_MESH_MAX_TRIANGLES: usize = 128;

const SHAPE_TYPES: [&str; 3] = ["BSTriShape", "BSSubIndexTriShape", "BSMeshLODTriShape"];
const NODE_TYPES: [&str; 5] = ["NiNode", "BSFadeNode", "BSLeafAnimNode", "BSOrderedNode", "NiBillboardNode"];
const BSX_HAVOK_MASK: i64 = 0x02;

type V3 = [f32; 3];
type M4 = [[f32; 4]; 4];

const LAYERS: [(&str, i64); 12] = [
    ("STATIC", 1), ("ANIMSTATIC", 2), ("TRANSPARENT", 3), ("CLUTTER", 4), ("WEAPON", 5),
    ("PROJECTILE", 6), ("NPC", 7), ("TERRAIN", 13), ("BIPED", 14), ("TREES", 15),
    ("DEADBIP", 17), ("CHARCONTROLLER", 30),
];

/// Collision layer table for the profile (the FO4/Skyrim/Starfield tables are identical).
pub fn get_collision_layers(_profile: Option<&GameProfile>) -> &'static [(&'static str, i64)] {
    &LAYERS
}

fn layer_value(layers: &[(&str, i64)], name: &str) -> i64 {
    layers
        .iter()
        .find(|(n, _)| *n == name)
        .or_else(|| layers.iter().find(|(n, _)| *n == "STATIC"))
        .map_or(1, |(_, v)| *v)
}

fn profile_havok_scale(profile: Option<&GameProfile>) -> f64 {
    profile.and_then(|p| p.havok_scale).filter(|s| *s != 0.0).unwrap_or(HAVOK_SCALE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShapeType {
    ConvexHull,
    ConvexFit,
    Box,
    Capsule,
    Cylinder,
    Sphere,
    Auto,
    List,
    Mopp,
    CompressedMesh,
    Mesh,
    AutoCompressedMesh,
}

impl ShapeType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConvexHull => "convex_hull",
            Self::ConvexFit => "convex_fit",
            Self::Box => "box",
            Self::Capsule => "capsule",
            Self::Cylinder => "cylinder",
            Self::Sphere => "sphere",
            Self::Auto => "auto",
            Self::List => "list",
            Self::Mopp => "mopp",
            Self::CompressedMesh => "compressed_mesh",
            Self::Mesh => "mesh",
            Self::AutoCompressedMesh => "auto_compressed_mesh",
        }
    }

    fn is_mesh(self) -> bool {
        matches!(self, Self::CompressedMesh | Self::Mesh | Self::AutoCompressedMesh)
    }
}

impl std::str::FromStr for ShapeType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s {
            "convex_hull" => Self::ConvexHull,
            "convex_fit" => Self::ConvexFit,
            "box" => Self::Box,
            "capsule" => Self::Capsule,
            "cylinder" => Self::Cylinder,
            "sphere" => Self::Sphere,
            "auto" => Self::Auto,
            "list" => Self::List,
            "mopp" => Self::Mopp,
            "compressed_mesh" => Self::CompressedMesh,
            "mesh" => Self::Mesh,
            "auto_compressed_mesh" => Self::AutoCompressedMesh,
            other => return Err(format!("Unknown shape_type: {other}")),
        })
    }
}

#[derive(Debug, Clone)]
pub struct CollisionParams<'a> {
    pub shape_type: ShapeType,
    /// Source shape blocks; `None` discovers the BSTriShapes under the node.
    pub source_block_ids: Option<Vec<usize>>,
    pub layer: &'a str,
    pub material: Option<CollisionMaterial>,
    pub mass: f64,
    pub friction: f64,
    pub restitution: f64,
    pub radius: f64,
    /// Replace existing collision; `false` merges into a `bhkListShape` (legacy chain only).
    pub replace: bool,
    pub profile: Option<&'a GameProfile>,
    pub include_child_nodes: bool,
    /// FO4: every keyframed body's motion is centred on its hull's middle, the centre of mass a chassis the plugin gives a
    /// mass drives with (otherwise the body's origin). Pass it on every call for the model: each call re-bakes all bodies.
    pub hull_mass: bool,
}

impl Default for CollisionParams<'_> {
    fn default() -> Self {
        Self {
            shape_type: ShapeType::ConvexHull,
            source_block_ids: None,
            layer: "STATIC",
            material: None,
            mass: 0.0,
            friction: 0.5,
            restitution: 0.4,
            radius: DEFAULT_RADIUS,
            replace: true,
            profile: None,
            include_child_nodes: true,
            hull_mass: false,
        }
    }
}

const IDENTITY: M4 = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

fn block_local_transform(block: &NifBlock) -> M4 {
    let rotation = rotation_rows(block.get_field("Rotation"));
    let scale = match block.get_field("Scale").and_then(super::access::num) {
        Some(s) if s != 0.0 => s,
        _ => 1.0,
    };
    let translation = vec3_lenient(block.get_field("Translation"));
    let mut m = IDENTITY;
    for i in 0..3 {
        for j in 0..3 {
            m[i][j] = (rotation[j][i] * scale) as f32;
        }
        m[i][3] = translation[i] as f32;
    }
    m
}

fn mat4_mul(a: &M4, b: &M4) -> M4 {
    let mut out = [[0f32; 4]; 4];
    for i in 0..4 {
        for j in 0..4 {
            let mut sum = 0f32;
            for k in 0..4 {
                sum += a[i][k] * b[k][j];
            }
            out[i][j] = sum;
        }
    }
    out
}

fn is_identity(t: &M4) -> bool {
    (0..4).all(|i| {
        (0..4).all(|j| {
            let target = if i == j { 1.0 } else { 0.0 };
            (t[i][j] - target).abs() <= 1e-8 + 1e-5 * target.abs()
        })
    })
}

fn transform_vertices(vertices: &[V3], transform: &M4) -> Vec<V3> {
    if is_identity(transform) {
        return vertices.to_vec();
    }
    vertices
        .iter()
        .map(|v| {
            [0, 1, 2].map(|i| {
                ((transform[i][0] * v[0] + transform[i][1] * v[1]) + transform[i][2] * v[2])
                    + transform[i][3]
            })
        })
        .collect()
}

pub(super) fn extract_vertices(nif: &NifFile, block_id: usize) -> Option<Vec<V3>> {
    super::access::vertex_positions(nif.get_block(block_id)?)
}

pub(super) fn extract_triangles(nif: &NifFile, block_id: usize) -> Option<Vec<[i32; 3]>> {
    super::access::triangle_indices(nif.get_block(block_id)?)
}

/// Triangles of several shapes, indices offset into the concatenated vertices.
fn collect_all_triangles(nif: &NifFile, source_block_ids: &[usize]) -> Vec<[i32; 3]> {
    let mut all = Vec::new();
    let mut offset = 0i32;
    for &sid in source_block_ids {
        if let (Some(tris), Some(verts)) = (extract_triangles(nif, sid), extract_vertices(nif, sid)) {
            all.extend(tris.iter().map(|t| t.map(|i| i + offset)));
            offset += verts.len() as i32;
        }
    }
    all
}

fn child_refs(block: &NifBlock) -> Vec<i32> {
    ref_list(block.get_field("Children"))
}

fn auto_discover_shape_sources(
    nif: &NifFile,
    node_block_id: usize,
    include_child_nodes: bool,
) -> Vec<(usize, M4)> {
    let Some(node) = nif.get_block(node_block_id) else {
        return Vec::new();
    };
    if SHAPE_TYPES.contains(&node.type_name.as_str()) {
        return vec![(node_block_id, IDENTITY)];
    }
    fn walk(nif: &NifFile, id: usize, parent: &M4, visited: &mut HashSet<usize>, out: &mut Vec<(usize, M4)>) {
        if !visited.insert(id) {
            return;
        }
        let Some(block) = nif.get_block(id) else {
            return;
        };
        let transform = mat4_mul(parent, &block_local_transform(block));
        if SHAPE_TYPES.contains(&block.type_name.as_str()) {
            out.push((id, transform));
            return;
        }
        if !NODE_TYPES.contains(&block.type_name.as_str()) {
            return;
        }
        for child in child_refs(block) {
            if child >= 0 {
                walk(nif, child as usize, &transform, visited, out);
            }
        }
    }
    let mut visited = HashSet::new();
    let mut out = Vec::new();
    for child in child_refs(node) {
        if child < 0 {
            continue;
        }
        let skip = !include_child_nodes
            && nif
                .get_block(child as usize)
                .is_some_and(|c| NODE_TYPES.contains(&c.type_name.as_str()));
        if !skip {
            walk(nif, child as usize, &IDENTITY, &mut visited, &mut out);
        }
    }
    out
}

pub(super) fn auto_discover_shapes(nif: &NifFile, node_block_id: usize, include_child_nodes: bool) -> Vec<usize> {
    auto_discover_shape_sources(nif, node_block_id, include_child_nodes)
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

fn collect_source_vertices(
    nif: &NifFile,
    node_block_id: usize,
    source_block_ids: Option<&[usize]>,
    include_child_nodes: bool,
) -> (Vec<usize>, Vec<Vec<V3>>) {
    let sources: Vec<(usize, M4)> = match source_block_ids {
        None => auto_discover_shape_sources(nif, node_block_id, include_child_nodes),
        Some(ids) => {
            let discovered: HashMap<usize, M4> =
                auto_discover_shape_sources(nif, node_block_id, true).into_iter().collect();
            ids.iter()
                .map(|id| (*id, discovered.get(id).copied().unwrap_or(IDENTITY)))
                .collect()
        }
    };
    let mut resolved = Vec::new();
    let mut clouds = Vec::new();
    for (sid, transform) in sources {
        if let Some(verts) = extract_vertices(nif, sid).filter(|v| v.len() >= 3) {
            resolved.push(sid);
            clouds.push(transform_vertices(&verts, &transform));
        }
    }
    (resolved, clouds)
}

fn vstack(clouds: &[Vec<V3>]) -> Vec<V3> {
    clouds.iter().flatten().copied().collect()
}

fn submesh_vertices_for_components(verts: &[V3], triangles: Option<&[[i32; 3]]>) -> Vec<Vec<V3>> {
    if verts.is_empty() {
        return Vec::new();
    }
    let all: Vec<usize> = (0..verts.len()).collect();
    let Some(triangles) = triangles.filter(|t| !t.is_empty()) else {
        return vec![all.iter().map(|i| verts[*i]).collect()];
    };
    let n = verts.len();
    let mut adjacency: Vec<std::collections::BTreeSet<usize>> = vec![Default::default(); n];
    for t in triangles {
        let [v1, v2, v3] = t.map(|i| i as i64);
        if v1.min(v2).min(v3) < 0 || v1.max(v2).max(v3) >= n as i64 {
            continue;
        }
        let (a, b, c) = (v1 as usize, v2 as usize, v3 as usize);
        adjacency[a].extend([b, c]);
        adjacency[b].extend([a, c]);
        adjacency[c].extend([a, b]);
    }
    let mut visited = vec![false; n];
    let mut clouds = Vec::new();
    for start in 0..n {
        if visited[start] {
            continue;
        }
        let mut stack = vec![start];
        let mut component = Vec::new();
        while let Some(current) = stack.pop() {
            if visited[current] {
                continue;
            }
            visited[current] = true;
            component.push(current);
            stack.extend(adjacency[current].iter().filter(|v| !visited[**v]));
        }
        clouds.push(component.iter().map(|i| verts[*i]).collect());
    }
    clouds
}

fn bbox_collision_mesh(vertices: &[V3]) -> (Vec<V3>, Vec<[i32; 3]>) {
    let mins = [0, 1, 2].map(|a| vertices.iter().map(|v| v[a]).fold(f32::INFINITY, f32::min));
    let maxs = [0, 1, 2].map(|a| vertices.iter().map(|v| v[a]).fold(f32::NEG_INFINITY, f32::max));
    let [x0, y0, z0] = mins;
    let [x1, y1, z1] = maxs;
    let verts = vec![
        [x0, y0, z0], [x1, y0, z0], [x1, y1, z0], [x0, y1, z0],
        [x0, y0, z1], [x1, y0, z1], [x1, y1, z1], [x0, y1, z1],
    ];
    // Outward winding: hknp compressed-mesh collision is one-sided.
    let tris = vec![
        [0, 2, 1], [0, 3, 2], [4, 5, 6], [4, 6, 7], [0, 5, 4], [0, 1, 5],
        [1, 6, 5], [1, 2, 6], [2, 7, 6], [2, 3, 7], [3, 4, 7], [3, 0, 4],
    ];
    (verts, tris)
}

fn triangle_mesh_has_closed_edges(triangles: &[[i32; 3]], vertex_count: usize) -> bool {
    if triangles.is_empty() {
        return false;
    }
    let mut counts: HashMap<(i32, i32), u32> = HashMap::new();
    for &[a, b, c] in triangles {
        if a == b || b == c || a == c {
            return false;
        }
        if [a, b, c].iter().any(|v| *v < 0 || *v as usize >= vertex_count) {
            return false;
        }
        for (v0, v1) in [(a, b), (b, c), (c, a)] {
            *counts.entry((v0.min(v1), v0.max(v1))).or_default() += 1;
        }
    }
    counts.values().all(|c| *c == 2)
}

fn to_u32_triangles(triangles: &[[i32; 3]]) -> Vec<[u32; 3]> {
    triangles.iter().map(|t| t.map(|i| i as u32)).collect()
}

type SimplifiedMesh = (Vec<V3>, Vec<[i32; 3]>, bool);

/// Reduce a mesh to FO4 compressed-mesh limits; the flag says it was simplified.
fn simplify_mesh_for_compressed_collision(
    vertices: &[V3],
    triangles: &[[i32; 3]],
) -> Result<SimplifiedMesh, String> {
    if vertices.len() <= COMPRESSED_MESH_MAX_VERTICES && triangles.len() <= COMPRESSED_MESH_MAX_TRIANGLES {
        return Ok((vertices.to_vec(), triangles.to_vec(), false));
    }
    let (out_v, out_t) = havok::decimate_mesh(vertices, &to_u32_triangles(triangles), COMPRESSED_MESH_MAX_TRIANGLES)
        .map_err(|e| e.to_string())?;
    let out_t: Vec<[i32; 3]> = out_t.iter().map(|t| t.map(|i| i as i32)).collect();
    if out_v.len() > COMPRESSED_MESH_MAX_VERTICES
        || out_t.len() > COMPRESSED_MESH_MAX_TRIANGLES
        || !triangle_mesh_has_closed_edges(&out_t, out_v.len())
    {
        let (v, t) = bbox_collision_mesh(vertices);
        return Ok((v, t, true));
    }
    Ok((out_v, out_t, true))
}

fn norm3_f32(v: V3) -> f32 {
    ((v[0] * v[0] + v[1] * v[1]) + v[2] * v[2]).sqrt()
}

fn unique_points(verts: &[V3]) -> Vec<V3> {
    let tolerance = 1e-5f32;
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for v in verts {
        let key = v.map(|c| (c / tolerance).round_ties_even() as i64);
        if seen.insert(key) {
            unique.push(*v);
        }
    }
    unique
}

/// Symmetric 3x3 eigenvectors by Jacobi rotations, columns ascending by eigenvalue.
pub fn eigenvectors_ascending(mut a: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut v = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    for _ in 0..64 {
        if a[0][1].abs() + a[0][2].abs() + a[1][2].abs() < 1e-18 {
            break;
        }
        for (p, q) in [(0, 1), (0, 2), (1, 2)] {
            if a[p][q].abs() < 1e-300 {
                continue;
            }
            let theta = (a[q][q] - a[p][p]) / (2.0 * a[p][q]);
            let t = if theta == 0.0 {
                1.0
            } else {
                theta.signum() / (theta.abs() + (theta * theta + 1.0).sqrt())
            };
            let c = 1.0 / (t * t + 1.0).sqrt();
            let s = t * c;
            for row in a.iter_mut() {
                let (akp, akq) = (row[p], row[q]);
                row[p] = c * akp - s * akq;
                row[q] = s * akp + c * akq;
            }
            let (mut rp, mut rq) = (a[p], a[q]);
            for (x, y) in rp.iter_mut().zip(rq.iter_mut()) {
                let (apk, aqk) = (*x, *y);
                *x = c * apk - s * aqk;
                *y = s * apk + c * aqk;
            }
            a[p] = rp;
            a[q] = rq;
            for row in v.iter_mut() {
                let (vkp, vkq) = (row[p], row[q]);
                row[p] = c * vkp - s * vkq;
                row[q] = s * vkp + c * vkq;
            }
        }
    }
    let mut order = [0usize, 1, 2];
    order.sort_by(|&i, &j| a[i][i].total_cmp(&a[j][j]));
    let mut out = [[0.0; 3]; 3];
    for (col, &src) in order.iter().enumerate() {
        for row in 0..3 {
            out[row][col] = v[row][src];
        }
    }
    out
}

fn add_unique_direction(directions: &mut Vec<[f64; 3]>, direction: [f64; 3]) {
    let norm = (direction[0] * direction[0] + direction[1] * direction[1] + direction[2] * direction[2]).sqrt();
    if norm <= 1e-8 {
        return;
    }
    let unit = direction.map(|c| c / norm);
    let key = |d: &[f64; 3]| d.map(|c| ((c * 1e6).round_ties_even() / 1e6).to_bits());
    let unit_key = key(&unit);
    if !directions.iter().any(|d| key(d) == unit_key) {
        directions.push(unit);
    }
}

fn convex_fit_support_directions(verts: &[V3]) -> Vec<[f64; 3]> {
    let mut coeffs = Vec::new();
    for x in [-1.0, 0.0, 1.0] {
        for y in [-1.0, 0.0, 1.0] {
            for z in [-1.0, 0.0, 1.0] {
                if (x, y, z) != (0.0, 0.0, 0.0) {
                    coeffs.push([x, y, z]);
                }
            }
        }
    }
    let mut directions = Vec::new();
    for c in &coeffs {
        add_unique_direction(&mut directions, *c);
    }
    if verts.len() >= 3 {
        let mut mean = [0f32; 3];
        for v in verts {
            for a in 0..3 {
                mean[a] += v[a];
            }
        }
        let mean = mean.map(|s| s / verts.len() as f32);
        let mut cov = [[0.0f64; 3]; 3];
        for v in verts {
            let c = [0, 1, 2].map(|a| f64::from(v[a]) - f64::from(mean[a]));
            for i in 0..3 {
                for j in 0..3 {
                    cov[i][j] += c[i] * c[j];
                }
            }
        }
        let denom = (verts.len().saturating_sub(1)).max(1) as f64;
        for row in cov.iter_mut() {
            for cell in row.iter_mut() {
                *cell /= denom;
            }
        }
        let axes = eigenvectors_ascending(cov);
        for c in &coeffs {
            let d = [0, 1, 2].map(|i| axes[i][0] * c[0] + axes[i][1] * c[1] + axes[i][2] * c[2]);
            add_unique_direction(&mut directions, d);
        }
    }
    directions
}

pub fn simplify_convex_fit_vertices(verts: &[V3], max_points: usize) -> Vec<V3> {
    let verts = unique_points(verts);
    if verts.len() <= max_points {
        return verts;
    }
    let mut center = [0f32; 3];
    for v in &verts {
        for a in 0..3 {
            center[a] += v[a];
        }
    }
    let center = center.map(|s| s / verts.len() as f32);
    let centered: Vec<V3> = verts.iter().map(|v| [0, 1, 2].map(|a| v[a] - center[a])).collect();

    let mut candidates = Vec::new();
    for direction in convex_fit_support_directions(&verts) {
        let mut best = (0usize, f64::NEG_INFINITY);
        for (i, c) in centered.iter().enumerate() {
            let d = f64::from(c[0]) * direction[0] + f64::from(c[1]) * direction[1] + f64::from(c[2]) * direction[2];
            if d > best.1 {
                best = (i, d);
            }
        }
        candidates.push(verts[best.0]);
    }
    let candidates = unique_points(&candidates);
    if candidates.len() <= max_points {
        return candidates;
    }

    let extents = [0, 1, 2].map(|a| {
        let lo = verts.iter().map(|v| v[a]).fold(f32::INFINITY, f32::min);
        let hi = verts.iter().map(|v| v[a]).fold(f32::NEG_INFINITY, f32::max);
        let e = hi - lo;
        if e > 1e-6 { e } else { 1.0 }
    });
    let normalized: Vec<V3> = candidates
        .iter()
        .map(|v| [0, 1, 2].map(|a| (v[a] - center[a]) / extents[a]))
        .collect();
    let first = normalized
        .iter()
        .enumerate()
        .fold((0, f32::NEG_INFINITY), |best, (i, v)| {
            let n = norm3_f32(*v);
            if n > best.1 { (i, n) } else { best }
        })
        .0;
    let distance_to = |index: usize| -> Vec<f32> {
        normalized
            .iter()
            .map(|v| norm3_f32([0, 1, 2].map(|a| v[a] - normalized[index][a])))
            .collect()
    };
    let mut selected = vec![first];
    let mut min_distances = distance_to(first);
    while selected.len() < max_points {
        for &s in &selected {
            min_distances[s] = -1.0;
        }
        let (next, value) = min_distances
            .iter()
            .enumerate()
            .fold((0, f32::NEG_INFINITY), |best, (i, d)| if *d > best.1 { (i, *d) } else { best });
        if value < 0.0 {
            break;
        }
        selected.push(next);
        for (current, d) in min_distances.iter_mut().zip(distance_to(next)) {
            *current = current.min(d);
        }
    }
    selected.iter().map(|i| candidates[*i]).collect()
}

fn aabb_box_vertices(vertices: &[V3]) -> Vec<V3> {
    let min = [0, 1, 2].map(|a| vertices.iter().map(|v| v[a]).fold(f32::INFINITY, f32::min));
    let max = [0, 1, 2].map(|a| vertices.iter().map(|v| v[a]).fold(f32::NEG_INFINITY, f32::max));
    let mut out = Vec::with_capacity(8);
    for x in [min[0], max[0]] {
        for y in [min[1], max[1]] {
            for z in [min[2], max[2]] {
                out.push([x, y, z]);
            }
        }
    }
    out
}

pub fn create_convex_shape(
    nif: &mut NifFile,
    verts_nif: &[V3],
    radius: f64,
    havok_scale_factor: f64,
) -> Option<usize> {
    let (hull_verts, hull_planes) = havok::convex_hull_simple(verts_nif).ok()?;
    let s = 1.0 / havok_scale_factor;
    let vertices: Vec<NifValue> = hull_verts
        .iter()
        .map(|v| vec4_value([f64::from(v[0]) * s, f64::from(v[1]) * s, f64::from(v[2]) * s, 0.0]))
        .collect();
    let normals: Vec<NifValue> = hull_planes
        .iter()
        .map(|p| vec4_value([f64::from(p[0]), f64::from(p[1]), f64::from(p[2]), f64::from(p[3]) * s]))
        .collect();
    Some(nif.add_block_zeroed(
        "bhkConvexVerticesShape",
        [
            ("Num Vertices", NifValue::UInt(vertices.len() as u64)),
            ("Vertices", NifValue::Array(vertices)),
            ("Num Normals", NifValue::UInt(normals.len() as u64)),
            ("Normals", NifValue::Array(normals)),
            ("Radius", NifValue::Float(radius)),
        ],
    ))
}

/// `bhkBoxShape` inside a `bhkTransformShape`; returns `(transform_id, box_id)`.
pub fn create_box_shape(
    nif: &mut NifFile,
    verts_nif: &[V3],
    radius: f64,
    havok_scale_factor: f64,
) -> Option<(usize, usize)> {
    if verts_nif.is_empty() {
        return None;
    }
    // Scaled in f32, as numpy does when scaling by a Python float.
    let s = (1.0 / havok_scale_factor) as f32;
    let mins = [0, 1, 2].map(|a| verts_nif.iter().map(|v| v[a]).fold(f32::INFINITY, f32::min));
    let maxs = [0, 1, 2].map(|a| verts_nif.iter().map(|v| v[a]).fold(f32::NEG_INFINITY, f32::max));
    let center = [0, 1, 2].map(|a| (mins[a] + maxs[a]) / 2.0);
    let half = [0, 1, 2].map(|a| (maxs[a] - mins[a]) / 2.0);
    let box_id = nif.add_block_zeroed(
        "bhkBoxShape",
        [
            ("Dimensions", vec3_value(half.map(|h| f64::from(h * s)))),
            ("Radius", NifValue::Float(radius)),
        ],
    );
    let transform = nif.add_block_zeroed(
        "bhkTransformShape",
        [
            ("Shape", NifValue::Ref(box_id as i32)),
            ("Transform", translation_transform(center.map(|c| f64::from(c * s)))),
            ("Radius", NifValue::Float(radius)),
        ],
    );
    Some((transform, box_id))
}

pub(super) fn create_list_shape(nif: &mut NifFile, shape_ids: &[usize]) -> Option<usize> {
    if shape_ids.is_empty() {
        return None;
    }
    Some(nif.add_block_zeroed(
        "bhkListShape",
        [
            ("Num Sub Shapes", NifValue::UInt(shape_ids.len() as u64)),
            (
                "Sub Shapes",
                NifValue::Array(shape_ids.iter().map(|i| NifValue::Ref(*i as i32)).collect()),
            ),
        ],
    ))
}

#[allow(clippy::too_many_arguments)] // call sites pass the full hierarchy spec positionally
pub(super) fn build_hierarchy(
    nif: &mut NifFile,
    parent_node_id: usize,
    shape_id: usize,
    layer: &str,
    mass: f64,
    friction: f64,
    restitution: f64,
    layers: &[(&str, i64)],
) -> Option<(usize, usize)> {
    nif.get_block(parent_node_id)?;
    let value = layer_value(layers, layer);
    let filter = || {
        structure([
            ("Layer", NifValue::Int(value)),
            ("Flags", NifValue::UInt(0)),
            ("Group", NifValue::UInt(0)),
        ])
    };
    let rigid_body = nif.add_block_zeroed("bhkRigidBody", []);
    let body = &mut nif.blocks[rigid_body];
    body.set_field("Shape", NifValue::Ref(shape_id as i32));
    body.set_field("Havok Filter", filter());
    let mut info = match body.get_field("Rigid Body Info") {
        Some(NifValue::Struct(fields)) => fields.clone(),
        _ => Default::default(),
    };
    info.insert("Havok Filter".into(), filter());
    info.insert("Mass".into(), NifValue::Float(mass));
    info.insert("Friction".into(), NifValue::Float(friction));
    info.insert("Restitution".into(), NifValue::Float(restitution));
    // Dynamic bodies get MO_SYS_DYNAMIC, static ones MO_SYS_FIXED.
    info.insert("Motion System".into(), NifValue::UInt(if mass > 0.0 { 1 } else { 7 }));
    info.insert("Quality Type".into(), NifValue::UInt(1));
    body.set_field("Rigid Body Info", NifValue::Struct(info));

    let collision = nif.add_block_zeroed(
        "bhkCollisionObject",
        [
            ("Flags", NifValue::UInt(0x81)),
            ("Target", NifValue::Ref(parent_node_id as i32)),
            ("Body", NifValue::Ref(rigid_body as i32)),
        ],
    );
    nif.blocks[parent_node_id].set_field("Collision Object", NifValue::Ref(collision as i32));
    Some((collision, rigid_body))
}

fn find_parent_node_id(nif: &NifFile, child_id: usize) -> Option<usize> {
    nif.blocks
        .iter()
        .filter(|b| NODE_TYPES.contains(&b.type_name.as_str()))
        .find(|b| child_refs(b).contains(&(child_id as i32)))
        .map(|b| b.block_id)
}

fn find_scene_root_id(nif: &NifFile, node_block_id: usize) -> usize {
    let mut current = node_block_id;
    let mut seen = HashSet::new();
    while seen.insert(current) {
        match find_parent_node_id(nif, current) {
            Some(parent) => current = parent,
            None => return current,
        }
    }
    if nif.get_block(0).is_some() { 0 } else { node_block_id }
}

pub fn ensure_root_havok_bsx_flag(nif: &mut NifFile, node_block_id: usize) {
    let root_id = find_scene_root_id(nif, node_block_id);
    let Some(root) = nif.get_block(root_id) else {
        return;
    };
    let mut extra_ids = array(root.get_field("Extra Data List")).to_vec();
    for extra in &extra_ids {
        let id = ref_id(extra);
        if id < 0 {
            continue;
        }
        if let Some(block) = nif.blocks.get_mut(id as usize)
            && block.type_name == "BSXFlags"
        {
            let flags = block.get_field("Integer Data").map_or(0, NifValue::as_i64);
            block.set_field("Integer Data", NifValue::UInt((flags | BSX_HAVOK_MASK) as u64));
            return;
        }
    }
    let bsx = nif.add_block_zeroed(
        "BSXFlags",
        [
            ("Name", NifValue::String("BSX".into())),
            ("Integer Data", NifValue::UInt(BSX_HAVOK_MASK as u64)),
        ],
    );
    extra_ids.push(NifValue::Ref(bsx as i32));
    let count = extra_ids.len() as u64;
    let root = &mut nif.blocks[root_id];
    root.set_field("Extra Data List", NifValue::Array(extra_ids));
    root.set_field("Num Extra Data List", NifValue::UInt(count));
}

pub(super) fn find_collision_object(nif: &NifFile, node_block_id: usize) -> Option<usize> {
    let id = nif.ref_index(node_block_id, "Collision Object")?;
    matches!(nif.blocks[id].type_name.as_str(), "bhkCollisionObject" | "bhkNPCollisionObject").then_some(id)
}

pub(super) fn collect_collision_subtree(nif: &NifFile, coll_obj_id: usize) -> Vec<usize> {
    fn walk(nif: &NifFile, id: usize, visited: &mut HashSet<usize>, ids: &mut Vec<usize>) {
        let Some(block) = nif.get_block(id) else {
            return;
        };
        if !visited.insert(id) {
            return;
        }
        ids.push(id);
        for name in ["Body", "Data", "Shape", "Sub Shapes"] {
            match block.get_field(name) {
                Some(NifValue::Array(items)) => {
                    for item in items {
                        let r = ref_id(item);
                        if r >= 0 && matches!(item, NifValue::Ref(_) | NifValue::Int(_) | NifValue::UInt(_)) {
                            walk(nif, r as usize, visited, ids);
                        }
                    }
                }
                Some(value @ (NifValue::Ref(_) | NifValue::Int(_) | NifValue::UInt(_))) => {
                    let r = ref_id(value);
                    if r >= 0 {
                        walk(nif, r as usize, visited, ids);
                    }
                }
                _ => {}
            }
        }
    }
    let mut visited = HashSet::new();
    let mut ids = Vec::new();
    walk(nif, coll_obj_id, &mut visited, &mut ids);
    ids
}

fn physics_system_binary(nif: &NifFile, physics_system_id: usize) -> Option<Vec<u8>> {
    let block = nif.get_block(physics_system_id).filter(|b| b.type_name == "bhkPhysicsSystem")?;
    let data = field(block.get_field("Binary Data")?, "Data")?;
    let bytes = match data {
        NifValue::Bytes(bytes) => bytes.clone(),
        NifValue::Array(items) => items.iter().map(|v| (v.as_i64() & 0xFF) as u8).collect(),
        _ => return None,
    };
    (!bytes.is_empty()).then_some(bytes)
}

#[derive(Debug, Clone, Copy, Default)]
struct BodySummary {
    material_crc: Option<u32>,
    layer: Option<i64>,
}

fn blob_body_summary(blob: &[u8], body_id: i64) -> BodySummary {
    let Ok(text) = havok::havok_collision_summary(blob) else {
        return BodySummary::default();
    };
    let Ok(summary) = serde_json::from_str::<serde_json::Value>(&text) else {
        return BodySummary::default();
    };
    summary["bodies"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|b| b["body_id"].as_i64() == Some(body_id))
        .map(|b| BodySummary {
            material_crc: b["material_crc"].as_i64().and_then(|v| u32::try_from(v).ok()),
            layer: b["layer"].as_i64(),
        })
        .unwrap_or_default()
}

/// Orientation quaternion `[x, y, z, w]` of a rotation matrix (Shepperd's method).
pub(crate) fn matrix_to_quaternion_xyzw(m: &[[f64; 3]; 3]) -> [f64; 4] {
    let trace = m[0][0] + m[1][1] + m[2][2];
    let (w, x, y, z);
    if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        w = 0.25 * s;
        x = (m[2][1] - m[1][2]) / s;
        y = (m[0][2] - m[2][0]) / s;
        z = (m[1][0] - m[0][1]) / s;
    } else if m[0][0] > m[1][1] && m[0][0] > m[2][2] {
        let s = (1.0 + m[0][0] - m[1][1] - m[2][2]).sqrt() * 2.0;
        w = (m[2][1] - m[1][2]) / s;
        x = 0.25 * s;
        y = (m[0][1] + m[1][0]) / s;
        z = (m[0][2] + m[2][0]) / s;
    } else if m[1][1] > m[2][2] {
        let s = (1.0 + m[1][1] - m[0][0] - m[2][2]).sqrt() * 2.0;
        w = (m[0][2] - m[2][0]) / s;
        x = (m[0][1] + m[1][0]) / s;
        y = 0.25 * s;
        z = (m[1][2] + m[2][1]) / s;
    } else {
        let s = (1.0 + m[2][2] - m[0][0] - m[1][1]).sqrt() * 2.0;
        w = (m[1][0] - m[0][1]) / s;
        x = (m[0][2] + m[2][0]) / s;
        y = (m[1][2] + m[2][1]) / s;
        z = 0.25 * s;
    }
    [x, y, z, w]
}

/// Node world position (Havok units) and orientation `[x, y, z, w]`.
fn node_world_transform_havok(nif: &NifFile, node_block_id: usize, havok_scale: f64) -> ([f32; 3], [f32; 4]) {
    let mut parent_of: HashMap<usize, usize> = HashMap::new();
    for block in nif.blocks.iter().filter(|b| NODE_TYPES.contains(&b.type_name.as_str())) {
        for child in child_refs(block) {
            if child >= 0 {
                parent_of.insert(child as usize, block.block_id);
            }
        }
    }
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut current = Some(node_block_id);
    while let Some(id) = current {
        if !seen.insert(id) {
            break;
        }
        chain.push(id);
        current = parent_of.get(&id).copied();
    }
    chain.reverse();

    let mut world = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0f64]];
    for id in chain {
        let Some(block) = nif.get_block(id) else {
            continue;
        };
        let rows = rotation_rows(block.get_field("Rotation"));
        let scale = match block.get_field("Scale").and_then(super::access::num) {
            Some(s) if s != 0.0 => s,
            _ => 1.0,
        };
        let t = vec3_lenient(block.get_field("Translation"));
        let mut local = [[0.0; 4]; 4];
        for i in 0..3 {
            for j in 0..3 {
                local[i][j] = rows[j][i] * scale;
            }
            local[i][3] = t[i];
        }
        local[3][3] = 1.0;
        let mut product = [[0.0; 4]; 4];
        for i in 0..4 {
            for j in 0..4 {
                product[i][j] = (0..4).map(|k| world[i][k] * local[k][j]).sum();
            }
        }
        world = product;
    }
    let position = [0, 1, 2].map(|i| (world[i][3] / havok_scale) as f32);
    let rotation = [0, 1, 2].map(|i| [world[i][0], world[i][1], world[i][2]]);
    (position, matrix_to_quaternion_xyzw(&rotation).map(|c| c as f32))
}

#[derive(Debug, Clone, PartialEq)]
pub enum BodySpec {
    Polytope(Vec<V3>),
    CompressedMesh { vertices: Vec<V3>, triangles: Vec<[u32; 3]> },
    Compound(Vec<Vec<V3>>),
}

type NativeBody = (String, Vec<V3>, Option<Vec<[u32; 3]>>, Option<Vec<(String, Vec<V3>, Option<Vec<[u32; 3]>>)>>);

impl BodySpec {
    fn is_mesh(&self) -> bool {
        matches!(self, Self::CompressedMesh { .. })
    }

    fn to_native(&self) -> NativeBody {
        match self {
            Self::Polytope(v) => ("polytope".into(), v.clone(), None, None),
            Self::CompressedMesh { vertices, triangles } => {
                ("compressed_mesh".into(), vertices.clone(), Some(triangles.clone()), None)
            }
            Self::Compound(children) => (
                "compound".into(),
                Vec::new(),
                None,
                Some(children.iter().map(|v| ("polytope".to_string(), v.clone(), None)).collect()),
            ),
        }
    }
}

fn body_spec_from_preview(blob: &[u8], body_id: i64) -> Result<BodySpec, String> {
    let text = havok::havok_collision_preview(blob, 1.0, usize::try_from(body_id).ok()).map_err(|e| e.to_string())?;
    let preview: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let meshes = preview["meshes"].as_array().cloned().unwrap_or_default();
    if meshes.is_empty() {
        return Err(format!("no preview geometry for body {body_id}"));
    }
    let vertices_of = |mesh: &serde_json::Value| -> Vec<V3> {
        mesh["mesh"]["vertices"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| ["x", "y", "z"].map(|k| v[k].as_f64().unwrap_or(0.0) as f32))
            .collect()
    };
    if meshes.len() == 1 && meshes[0]["shape_type"] == "compressed_mesh" {
        let triangles = meshes[0]["mesh"]["triangles"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| ["v1", "v2", "v3"].map(|k| t[k].as_u64().unwrap_or(0) as u32))
            .collect();
        return Ok(BodySpec::CompressedMesh { vertices: vertices_of(&meshes[0]), triangles });
    }
    if meshes.len() > 1 {
        let children: Vec<Vec<V3>> = meshes.iter().map(vertices_of).filter(|v| v.len() >= 3).collect();
        if !children.is_empty() {
            return Ok(BodySpec::Compound(children));
        }
    }
    let vertices: Vec<V3> = meshes.iter().flat_map(vertices_of).collect();
    if vertices.len() < 3 {
        return Err(format!("body {body_id} preview has no usable vertices"));
    }
    Ok(BodySpec::Polytope(vertices))
}

fn divide_by_scale(vertices: &[V3], havok_scale: f64) -> Vec<V3> {
    let s = havok_scale as f32;
    vertices.iter().map(|v| v.map(|c| c / s)).collect()
}

fn mesh_spec(
    vertices: &[V3],
    triangles: &[[i32; 3]],
    shape_type: ShapeType,
    havok_scale: f64,
    warnings: &mut Vec<String>,
) -> Result<BodySpec, String> {
    let (vertices, triangles) = if shape_type == ShapeType::AutoCompressedMesh {
        let (v, t, simplified) = simplify_mesh_for_compressed_collision(vertices, triangles)?;
        if simplified {
            warnings.push("simplified compressed mesh collision to fit FO4 hknpCompressedMeshShape limits".into());
        }
        (v, t)
    } else {
        (vertices.to_vec(), triangles.to_vec())
    };
    Ok(BodySpec::CompressedMesh {
        vertices: divide_by_scale(&vertices, havok_scale),
        triangles: to_u32_triangles(&triangles),
    })
}

/// Vanilla parity: a single FO4 static world-collision body is a concave compressed mesh. A convex polytope on the STATIC
/// layer inside a multi-body system crashes the workshop-placement sweep.
fn coerce_static_convex_to_compressed_mesh(shape_type: ShapeType, layer: &str, eligible: bool) -> ShapeType {
    if matches!(shape_type, ShapeType::ConvexHull | ShapeType::ConvexFit)
        && layer.eq_ignore_ascii_case("STATIC")
        && eligible
    {
        ShapeType::AutoCompressedMesh
    } else {
        shape_type
    }
}

fn body_spec_from_node_geometry(
    nif: &NifFile,
    node_block_id: usize,
    shape_type: ShapeType,
    source_block_ids: Option<&[usize]>,
    include_child_nodes: bool,
    profile: Option<&GameProfile>,
    layer: &str,
) -> Result<(BodySpec, Vec<String>), String> {
    let (source_ids, clouds) =
        collect_source_vertices(nif, node_block_id, source_block_ids, include_child_nodes);
    if clouds.is_empty() {
        return Err("No valid vertex data found in source shapes".into());
    }
    let havok_scale = profile_havok_scale(profile);
    let combined = vstack(&clouds);
    let mut warnings = Vec::new();
    let triangles = collect_all_triangles(nif, &source_ids);
    let shape_type = coerce_static_convex_to_compressed_mesh(
        shape_type,
        layer,
        clouds.len() <= 1 && !triangles.is_empty(),
    );
    if shape_type.is_mesh() {
        if triangles.is_empty() {
            return Err("No triangle data found for mesh collision".into());
        }
        let spec = mesh_spec(&combined, &triangles, shape_type, havok_scale, &mut warnings)?;
        return Ok((spec, warnings));
    }
    let verts = match shape_type {
        ShapeType::ConvexFit => simplify_convex_fit_vertices(&combined, SIMPLIFIED_CONVEX_FIT_MAX_POINTS),
        ShapeType::Box => aabb_box_vertices(&combined),
        _ => combined.clone(),
    };
    if matches!(shape_type, ShapeType::ConvexHull | ShapeType::ConvexFit | ShapeType::List | ShapeType::Auto)
        && clouds.len() > 1
    {
        let children = clouds
            .iter()
            .map(|component| {
                let verts = if shape_type == ShapeType::ConvexFit {
                    simplify_convex_fit_vertices(component, SIMPLIFIED_CONVEX_FIT_MAX_POINTS)
                } else {
                    component.clone()
                };
                divide_by_scale(&verts, havok_scale)
            })
            .collect();
        return Ok((BodySpec::Compound(children), warnings));
    }
    Ok((BodySpec::Polytope(divide_by_scale(&verts, havok_scale)), warnings))
}

fn body_spec_from_explicit_geometry(
    vertices: &[V3],
    triangles: Option<&[[i32; 3]]>,
    shape_type: ShapeType,
    profile: Option<&GameProfile>,
) -> Result<(BodySpec, Vec<String>), String> {
    let havok_scale = profile_havok_scale(profile);
    let mut warnings = Vec::new();
    if shape_type.is_mesh() {
        let triangles = triangles.filter(|t| !t.is_empty()).ok_or("Mesh collision requires triangle data")?;
        let spec = mesh_spec(vertices, triangles, shape_type, havok_scale, &mut warnings)?;
        return Ok((spec, warnings));
    }
    let verts = match shape_type {
        ShapeType::ConvexFit => simplify_convex_fit_vertices(vertices, SIMPLIFIED_CONVEX_FIT_MAX_POINTS),
        ShapeType::Box => aabb_box_vertices(vertices),
        _ => vertices.to_vec(),
    };
    Ok((BodySpec::Polytope(divide_by_scale(&verts, havok_scale)), warnings))
}

struct BodyEntry {
    collision_id: Option<usize>,
    spec: BodySpec,
    material_crc: Option<u32>,
    meta: (u8, [f32; 3], [f32; 4], String),
}

fn motion_type_for_layer(layer: i64, animstatic: i64) -> String {
    if layer == animstatic { "keyframed" } else { "static" }.to_string()
}

fn install_fo4_multi_body_collision(
    nif: &mut NifFile,
    node_block_id: usize,
    new_body: BodySpec,
    material_crc: Option<u32>,
    params: &CollisionParams,
) -> OperationResult {
    if nif.get_block(node_block_id).is_none() {
        return OperationResult::fail(format!("Node block {node_block_id} not found"));
    }
    let existing_target = find_collision_object(nif, node_block_id);
    if existing_target.is_some() && !params.replace {
        return OperationResult::fail("Collision already exists on target node");
    }
    let havok_scale = profile_havok_scale(params.profile);
    let layers = get_collision_layers(params.profile);
    let new_layer = layer_value(layers, params.layer);
    let animstatic = layer_value(layers, "ANIMSTATIC");

    let mut warnings = Vec::new();
    let mut old_physics_ids: HashSet<usize> = HashSet::new();
    let mut entries: Vec<BodyEntry> = Vec::new();

    let np_blocks: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|b| b.type_name == "bhkNPCollisionObject" && Some(b.block_id) != existing_target)
        .map(|b| b.block_id)
        .collect();
    for block_id in np_blocks {
        let block = &nif.blocks[block_id];
        let data_id = block.get_field("Data").map_or(-1, ref_id);
        let body_id = block.get_field("Body ID").map_or(-1, NifValue::as_i64);
        let target_id = block.get_field("Target").map(ref_id);
        if data_id < 0 || body_id < 0 {
            continue;
        }
        let Some(blob) = physics_system_binary(nif, data_id as usize) else {
            continue;
        };
        let summary = blob_body_summary(&blob, body_id);
        let preserved_layer = summary.layer.unwrap_or_else(|| layer_value(layers, "STATIC"));
        let spec = match body_spec_from_preview(&blob, body_id) {
            Ok(spec) => spec,
            Err(error) => {
                let Some(target) = target_id.filter(|t| *t >= 0) else {
                    warnings.push(format!("Skipped existing collision on block {block_id}: {error}"));
                    continue;
                };
                let layer_name = layers
                    .iter()
                    .find(|(_, v)| *v == preserved_layer)
                    .map_or("STATIC", |(n, _)| *n);
                match body_spec_from_node_geometry(
                    nif,
                    target as usize,
                    ShapeType::ConvexFit,
                    None,
                    true,
                    params.profile,
                    layer_name,
                ) {
                    Ok((spec, fallback_warnings)) => {
                        warnings.extend(fallback_warnings);
                        warnings.push(format!(
                            "Rebuilt existing collision on block {block_id} from target geometry because preview failed: {error}"
                        ));
                        spec
                    }
                    Err(fallback_error) => {
                        warnings.push(format!("Skipped existing collision on block {block_id}: {fallback_error}"));
                        continue;
                    }
                }
            }
        };
        let target = target_id.filter(|t| *t >= 0).map_or(node_block_id, |t| t as usize);
        let (position, orientation) = node_world_transform_havok(nif, target, havok_scale);
        entries.push(BodyEntry {
            collision_id: Some(block_id),
            spec,
            material_crc: summary.material_crc,
            meta: (
                (preserved_layer & 0xFF) as u8,
                position,
                orientation,
                motion_type_for_layer(preserved_layer, animstatic),
            ),
        });
        old_physics_ids.insert(data_id as usize);
    }

    let (position, orientation) = node_world_transform_havok(nif, node_block_id, havok_scale);
    entries.push(BodyEntry {
        collision_id: None,
        spec: new_body,
        material_crc,
        meta: (
            (new_layer & 0xFF) as u8,
            position,
            orientation,
            motion_type_for_layer(new_layer, animstatic),
        ),
    });
    // Vanilla ordering: compressed mesh bodies first, then polytopes/compounds.
    entries.sort_by_key(|e| u8::from(!e.spec.is_mesh()));

    let bodies: Vec<NativeBody> = entries.iter().map(|e| e.spec.to_native()).collect();
    let material_crcs: Option<Vec<Option<u32>>> = entries
        .iter()
        .any(|e| e.material_crc.is_some())
        .then(|| entries.iter().map(|e| e.material_crc).collect());
    let metas: Vec<(u8, [f32; 3], [f32; 4], String)> = entries.iter().map(|e| e.meta.clone()).collect();
    let blob = match havok::fo4_multi_body_collision_blob(
        bodies,
        params.friction as f32,
        params.restitution as f32,
        new_layer as u8,
        params.mass as f32,
        material_crcs,
        Some(metas),
        params.hull_mass,
    ) {
        Ok(blob) => blob,
        Err(error) => {
            return OperationResult::fail(format!("Collision generation failed: {error}")).with_warnings(warnings);
        }
    };

    if let Some(existing) = existing_target
        && let Some(old) = nif.blocks[existing].get_field("Data").map(ref_id).filter(|d| *d >= 0)
    {
        old_physics_ids.insert(old as usize);
    }

    let physics_system = nif.add_block_zeroed(
        "bhkPhysicsSystem",
        [("Binary Data", crate::cloth::bytes_to_byte_array(&blob))],
    );
    let collision_object = match existing_target {
        Some(existing) => existing,
        None => nif.add_block_zeroed("bhkNPCollisionObject", []),
    };
    {
        let object = &mut nif.blocks[collision_object];
        object.set_field("Flags", NifValue::UInt(0x80));
        object.set_field("Target", NifValue::Ref(node_block_id as i32));
    }
    nif.blocks[node_block_id].set_field("Collision Object", NifValue::Ref(collision_object as i32));
    for entry in &mut entries {
        entry.collision_id.get_or_insert(collision_object);
    }
    for (body_id, entry) in entries.iter().enumerate() {
        if let Some(block) = entry.collision_id.and_then(|id| nif.blocks.get_mut(id)) {
            block.set_field("Data", NifValue::Ref(physics_system as i32));
            block.set_field("Body ID", NifValue::UInt(body_id as u64));
        }
    }
    ensure_root_havok_bsx_flag(nif, node_block_id);

    old_physics_ids.remove(&physics_system);
    let mut physics_system_after = physics_system;
    if !old_physics_ids.is_empty() {
        let mut stale: Vec<usize> = old_physics_ids.into_iter().collect();
        stale.sort_unstable();
        // Collision ids stay snapshots: a live block id would shift on removal.
        physics_system_after -= stale.iter().filter(|id| **id < physics_system).count();
        nif.remove_blocks(&stale);
    }

    let mut modified = vec![physics_system_after];
    modified.extend(entries.iter().filter_map(|e| e.collision_id));
    OperationResult::ok(
        format!(
            "Generated FO4 multi-body collision ({} bodies, layer={}, blob={} bytes)",
            entries.len(),
            params.layer,
            blob.len()
        ),
        modified,
    )
    .with_warnings(warnings)
}

fn resolve_material_crc(params: &CollisionParams) -> Result<Option<u32>, String> {
    match resolve_collision_material(params.material.as_ref(), params.profile)? {
        None => Ok(None),
        Some(crc) => u32::try_from(crc)
            .map(Some)
            .map_err(|_| format!("Collision material out of range: {crc}")),
    }
}

fn is_fo4_packfile_profile(profile: Option<&GameProfile>) -> bool {
    profile.is_some_and(|p| matches!(p.id, "fo4" | "fo76"))
}

fn fo4_unsupported_shape(shape_type: ShapeType) -> OperationResult {
    OperationResult::fail(format!("Unknown shape_type for FO4: '{}'", shape_type.as_str()))
}

fn generate_fo4_collision(nif: &mut NifFile, node_block_id: usize, params: &CollisionParams) -> OperationResult {
    let material_crc = match resolve_material_crc(params) {
        Ok(crc) => crc,
        Err(error) => return OperationResult::fail(error),
    };
    if params.shape_type == ShapeType::Mopp {
        return fo4_unsupported_shape(params.shape_type);
    }
    let (spec, warnings) = match body_spec_from_node_geometry(
        nif,
        node_block_id,
        params.shape_type,
        params.source_block_ids.as_deref(),
        params.include_child_nodes,
        params.profile,
        params.layer,
    ) {
        Ok(result) => result,
        Err(error) => return OperationResult::fail(error),
    };
    let mut result = install_fo4_multi_body_collision(nif, node_block_id, spec, material_crc, params);
    let mut all = warnings;
    all.append(&mut result.warnings);
    result.warnings = all;
    result
}

fn generate_fo4_collision_from_geometry(
    nif: &mut NifFile,
    node_block_id: usize,
    vertices: &[V3],
    triangles: Option<&[[i32; 3]]>,
    shape_type: ShapeType,
    params: &CollisionParams,
) -> OperationResult {
    if vertices.len() < 3 {
        return OperationResult::fail("No valid collision geometry provided");
    }
    let material_crc = match resolve_material_crc(params) {
        Ok(crc) => crc,
        Err(error) => return OperationResult::fail(error),
    };
    if nif.get_block(node_block_id).is_none() {
        return OperationResult::fail(format!("Node block {node_block_id} not found"));
    }
    if shape_type == ShapeType::Mopp {
        return fo4_unsupported_shape(shape_type);
    }
    let (spec, warnings) = match body_spec_from_explicit_geometry(vertices, triangles, shape_type, params.profile) {
        Ok(result) => result,
        Err(error) => return OperationResult::fail(error),
    };
    let mut result = install_fo4_multi_body_collision(nif, node_block_id, spec, material_crc, params);
    let mut all = warnings;
    all.append(&mut result.warnings);
    result.warnings = all;
    result
}

fn generate_starfield_collision(nif: &mut NifFile, node_block_id: usize, params: &CollisionParams) -> OperationResult {
    let (source_ids, mut clouds) = collect_source_vertices(
        nif,
        node_block_id,
        params.source_block_ids.as_deref(),
        params.include_child_nodes,
    );
    if source_ids.is_empty() {
        return OperationResult::fail("No BSTriShape children found for collision generation");
    }
    if clouds.is_empty() {
        return OperationResult::fail("No valid vertex data found in source shapes");
    }
    if let Some(existing) = find_collision_object(nif, node_block_id) {
        if !params.replace {
            return OperationResult::fail("Merge mode not supported for Starfield collision");
        }
        remove_collision_subtree(nif, node_block_id, existing);
        clouds = collect_source_vertices(
            nif,
            node_block_id,
            if params.source_block_ids.is_none() { None } else { Some(&source_ids) },
            params.include_child_nodes,
        )
        .1;
        if clouds.is_empty() {
            return OperationResult::fail("No valid vertex data after removing old collision");
        }
    }
    let combined = vstack(&clouds);
    let layers = get_collision_layers(params.profile);
    let value = layer_value(layers, params.layer);
    let blob = match havok::starfield_convex_collision_blob(
        &combined,
        params.friction as f32,
        params.restitution as f32,
        value as u8,
        params.mass as f32,
    ) {
        Ok(blob) => blob,
        Err(error) => return OperationResult::fail(format!("Collision generation failed: {error}")),
    };
    let physics_system = nif.add_block_zeroed(
        "bhkPhysicsSystem",
        [("Binary Data", crate::cloth::bytes_to_byte_array(&blob))],
    );
    let collision = nif.add_block_zeroed(
        "bhkNPCollisionObject",
        [
            ("Flags", NifValue::UInt(0x81)),
            ("Target", NifValue::Ref(node_block_id as i32)),
            ("Data", NifValue::Ref(physics_system as i32)),
        ],
    );
    nif.blocks[node_block_id].set_field("Collision Object", NifValue::Ref(collision as i32));
    OperationResult::ok(
        format!(
            "Generated Starfield convex collision ({} vertices, layer={}, blob={} bytes)",
            combined.len(),
            params.layer,
            blob.len()
        ),
        vec![physics_system, collision],
    )
}

fn remove_collision_subtree(nif: &mut NifFile, node_block_id: usize, collision_id: usize) -> Vec<usize> {
    let subtree = collect_collision_subtree(nif, collision_id);
    nif.blocks[node_block_id].set_field("Collision Object", NifValue::Ref(-1));
    nif.remove_blocks(&subtree);
    subtree
}

/// Generate a full collision hierarchy on a node (e.g. the root `BSFadeNode`). FO4/FO76 emit `bhkNPCollisionObject` +
/// `bhkPhysicsSystem`, Starfield a tagged blob, everything else the legacy `bhkRigidBody` chain. `mopp` on an FO4/FO76
/// profile fails without modifying the file.
pub fn generate_collision(nif: &mut NifFile, node_block_id: usize, params: &CollisionParams) -> OperationResult {
    if nif.get_block(node_block_id).is_none() {
        return OperationResult::fail(format!("Node block {node_block_id} not found"));
    }
    if params.profile.is_some_and(|p| p.engine == "creation2") {
        return generate_starfield_collision(nif, node_block_id, params);
    }
    if is_fo4_packfile_profile(params.profile) {
        return generate_fo4_collision(nif, node_block_id, params);
    }

    let auto_sources = params.source_block_ids.is_none();
    let (mut source_ids, mut clouds) = collect_source_vertices(
        nif,
        node_block_id,
        params.source_block_ids.as_deref(),
        params.include_child_nodes,
    );
    if source_ids.is_empty() {
        return OperationResult::fail("No BSTriShape children found for collision generation");
    }
    if clouds.is_empty() {
        return OperationResult::fail("No valid vertex data found in source shapes");
    }

    let mut existing_shape: Option<usize> = None;
    if let Some(existing) = find_collision_object(nif, node_block_id) {
        if params.replace {
            remove_collision_subtree(nif, node_block_id, existing);
            (source_ids, clouds) = collect_source_vertices(
                nif,
                node_block_id,
                if auto_sources { None } else { Some(&source_ids) },
                params.include_child_nodes,
            );
            if clouds.is_empty() {
                return OperationResult::fail("No valid vertex data after removing old collision");
            }
        } else {
            existing_shape = existing_shape_of(nif, existing);
        }
    }
    let combined = vstack(&clouds);
    let triangles = collect_all_triangles(nif, &source_ids);
    let sources = LegacySources { combined: &combined, per_shape: &clouds, triangles: Some(&triangles) };
    finish_legacy_collision(nif, node_block_id, params, params.shape_type, params.shape_type, &sources, existing_shape, false)
}

struct LegacySources<'a> {
    combined: &'a [V3],
    per_shape: &'a [Vec<V3>],
    triangles: Option<&'a [[i32; 3]]>,
}

fn existing_shape_of(nif: &NifFile, collision_id: usize) -> Option<usize> {
    let body = nif.ref_index(collision_id, "Body")?;
    nif.ref_index(body, "Shape")
}

fn mopp_radius(profile: Option<&GameProfile>) -> f64 {
    if profile.is_some_and(|p| matches!(p.id, "fo3" | "fnv")) { RADIUS_OBLIVION } else { RADIUS_SKYRIM }
}

/// Create the legacy shape tree for `shape_type` and wire the collision hierarchy. `requested` is the shape type the caller
/// asked for (error text); `shape_type` is the effective type after coercion. `from_geometry` selects the explicit-geometry
/// flavour, which splits components itself and accepts `convex_fit`.
#[allow(clippy::too_many_arguments)] // mirrors the legacy collision call shape; bundling would touch every caller
fn finish_legacy_collision(
    nif: &mut NifFile,
    node_block_id: usize,
    params: &CollisionParams,
    requested: ShapeType,
    shape_type: ShapeType,
    sources: &LegacySources,
    existing_shape: Option<usize>,
    from_geometry: bool,
) -> OperationResult {
    let radius = params.radius;
    let combined = sources.combined;
    let triangles = sources.triangles.unwrap_or(&[]);
    let mut created: Vec<usize> = Vec::new();

    let clouds: Vec<Vec<V3>> = if from_geometry {
        submesh_vertices_for_components(combined, sources.triangles)
    } else {
        sources.per_shape.to_vec()
    };

    let top_shape = match shape_type {
        ShapeType::ConvexHull | ShapeType::ConvexFit if from_geometry || shape_type == ShapeType::ConvexHull => {
            let verts = if shape_type == ShapeType::ConvexFit {
                simplify_convex_fit_vertices(combined, SIMPLIFIED_CONVEX_FIT_MAX_POINTS)
            } else {
                combined.to_vec()
            };
            let Some(id) = create_convex_shape(nif, &verts, radius, HAVOK_SCALE) else {
                return OperationResult::fail("Failed to create convex hull shape");
            };
            created.push(id);
            id
        }
        ShapeType::Box => {
            let Some((transform_id, box_id)) = create_box_shape(nif, combined, radius, HAVOK_SCALE) else {
                return OperationResult::fail("Failed to create box shape");
            };
            created.extend([transform_id, box_id]);
            transform_id
        }
        ShapeType::Capsule => {
            let Some(id) = create_capsule_shape(nif, combined, HAVOK_SCALE) else {
                return OperationResult::fail("Failed to create capsule shape");
            };
            created.push(id);
            id
        }
        ShapeType::Cylinder => {
            let Some(id) = create_cylinder_shape(nif, combined, radius, HAVOK_SCALE) else {
                return OperationResult::fail("Failed to create cylinder shape");
            };
            created.push(id);
            id
        }
        ShapeType::Sphere => {
            let Some((transform_id, sphere_id)) = create_sphere_shape(nif, combined, radius, HAVOK_SCALE) else {
                return OperationResult::fail("Failed to create sphere shape");
            };
            created.extend([transform_id, sphere_id]);
            transform_id
        }
        ShapeType::Auto | ShapeType::List => {
            let ids: Vec<usize> = clouds
                .iter()
                .filter_map(|cloud| {
                    if shape_type == ShapeType::Auto {
                        pick_best_primitive(nif, cloud, radius)
                    } else {
                        create_convex_shape(nif, cloud, radius, HAVOK_SCALE)
                    }
                })
                .collect();
            if ids.is_empty() {
                return OperationResult::fail(match (shape_type, from_geometry) {
                    (ShapeType::Auto, _) => "Failed to create any auto-fit shapes",
                    (_, true) => "Failed to create any sub-shapes",
                    _ => "Failed to create any sub-shapes for compound collision",
                });
            }
            created.extend(&ids);
            if ids.len() == 1 {
                ids[0]
            } else {
                let Some(list) = create_list_shape(nif, &ids) else {
                    return OperationResult::fail("Failed to create list shape");
                };
                created.push(list);
                list
            }
        }
        ShapeType::Mopp => {
            if triangles.is_empty() {
                return OperationResult::fail(if from_geometry {
                    "MOPP collision requires triangle data"
                } else {
                    "No triangle data found for MOPP generation"
                });
            }
            let scale = profile_havok_scale(params.profile);
            let Some((mopp, packed, data)) =
                create_mopp_shape(nif, combined, triangles, mopp_radius(params.profile), scale)
            else {
                return OperationResult::fail("Failed to create MOPP shape");
            };
            created.extend([mopp, packed, data]);
            mopp
        }
        ShapeType::CompressedMesh => {
            if triangles.is_empty() {
                return OperationResult::fail(if from_geometry {
                    "Compressed mesh collision requires triangle data"
                } else {
                    "No triangle data for compressed mesh"
                });
            }
            let scale = profile_havok_scale(params.profile);
            let Some((shape, data)) =
                create_compressed_mesh_shape(nif, combined, triangles, scale, 0, RADIUS_SKYRIM)
            else {
                return OperationResult::fail("Failed to create compressed mesh shape");
            };
            created.extend([shape, data]);
            shape
        }
        _ => return OperationResult::fail(format!("Unknown shape_type: {}", requested.as_str())),
    };

    let mut shape_id = top_shape;
    if let Some(existing) = existing_shape.filter(|_| !params.replace)
        && let Some(merged) = create_list_shape(nif, &[existing, shape_id])
    {
        shape_id = merged;
        created.push(merged);
    }

    let layers = get_collision_layers(params.profile);
    let Some((collision_id, rigid_body_id)) = build_hierarchy(
        nif,
        node_block_id,
        shape_id,
        params.layer,
        params.mass,
        params.friction,
        params.restitution,
        layers,
    ) else {
        return OperationResult::fail("Failed to build collision hierarchy");
    };
    created.extend([collision_id, rigid_body_id]);
    let reported = if from_geometry { shape_type } else { requested };
    OperationResult::ok(
        format!(
            "Generated {} collision ({} vertices, layer={})",
            reported.as_str(),
            combined.len(),
            params.layer
        ),
        created,
    )
}

pub fn generate_collision_from_geometry(
    nif: &mut NifFile,
    node_block_id: usize,
    vertices: &[V3],
    triangles: Option<&[[i32; 3]]>,
    params: &CollisionParams,
) -> OperationResult {
    if nif.get_block(node_block_id).is_none() {
        return OperationResult::fail(format!("Node block {node_block_id} not found"));
    }
    if vertices.len() < 3 {
        return OperationResult::fail("No valid collision geometry provided");
    }
    let triangles = triangles.filter(|t| !t.is_empty());
    let mut shape_type = params.shape_type;
    if shape_type == ShapeType::ConvexHull && vertices.len() < 4 && triangles.is_some() {
        shape_type = ShapeType::CompressedMesh;
    }
    shape_type = coerce_static_convex_to_compressed_mesh(shape_type, params.layer, triangles.is_some());

    if is_fo4_packfile_profile(params.profile) {
        return generate_fo4_collision_from_geometry(nif, node_block_id, vertices, triangles, shape_type, params);
    }

    let mut existing_shape = None;
    if let Some(existing) = find_collision_object(nif, node_block_id) {
        if params.replace {
            remove_collision_subtree(nif, node_block_id, existing);
        } else {
            existing_shape = existing_shape_of(nif, existing);
        }
    }
    let sources = LegacySources { combined: vertices, per_shape: &[], triangles };
    finish_legacy_collision(nif, node_block_id, params, params.shape_type, shape_type, &sources, existing_shape, true)
}

pub fn remove_collision(nif: &mut NifFile, node_block_id: usize) -> OperationResult {
    if nif.get_block(node_block_id).is_none() {
        return OperationResult::fail(format!("Node block {node_block_id} not found"));
    }
    let Some(collision) = find_collision_object(nif, node_block_id) else {
        return OperationResult::fail("No collision object found on this node");
    };
    let subtree = remove_collision_subtree(nif, node_block_id, collision);
    OperationResult::ok(
        format!("Removed {} collision block(s) from node {node_block_id}", subtree.len()),
        vec![],
    )
}

pub fn create_convex_hull(nif: &mut NifFile, shape_block_id: usize) -> OperationResult {
    let Some(verts) = extract_vertices(nif, shape_block_id) else {
        return if nif.get_block(shape_block_id).is_none() {
            OperationResult::fail(format!("Block {shape_block_id} not found"))
        } else {
            OperationResult::fail("No vertex data")
        };
    };
    match create_convex_shape(nif, &verts, DEFAULT_RADIUS, HAVOK_SCALE) {
        Some(id) => OperationResult::ok(
            format!("Created convex hull with {} verts from block {shape_block_id}", verts.len()),
            vec![id],
        ),
        None => OperationResult::fail("Failed to create convex hull"),
    }
}

/// Rebuild a collision shape as `convex_hull`, `mopp` or `compressed_mesh`
/// from its vertices (and triangles where available).
pub fn convert_collision_shape(
    nif: &mut NifFile,
    block_id: usize,
    target_type: &str,
    profile: Option<&GameProfile>,
) -> OperationResult {
    let Some(block) = nif.get_block(block_id) else {
        return OperationResult::fail(format!("Block {block_id} not found"));
    };
    let source_type = block.type_name.clone();
    let havok_sf = profile_havok_scale(profile);

    let geometry: Result<(Vec<V3>, Vec<[i32; 3]>), OperationResult> = match source_type.as_str() {
        "bhkConvexVerticesShape" => {
            let raw = array(block.get_field("Vertices"));
            if raw.is_empty() {
                return OperationResult::fail("No vertices in convex shape");
            }
            let factor = havok_sf as f32;
            let verts: Vec<V3> = raw
                .iter()
                .map(|v| vec3_lenient(Some(v)).map(|c| c as f32 * factor))
                .collect();
            havok::convex_hull_triangles(&verts)
                .map(|(v, t)| (v, t.iter().map(|t| t.map(|i| i as i32)).collect()))
                .map_err(|e| OperationResult::fail(format!("Failed to triangulate convex hull: {e}")))
        }
        "bhkMoppBvTreeShape" => extract_mopp_geometry(nif, block_id, havok_sf)
            .map(|m: ExtractedMesh| (m.vertices, m.triangles))
            .map_err(OperationResult::fail),
        "bhkCompressedMeshShapeData" => extract_compressed_mesh(nif, block_id, havok_sf)
            .map(|m| (m.vertices, m.triangles))
            .map_err(OperationResult::fail),
        "bhkCompressedMeshShape" => match block.get_field("Data").map(ref_id).filter(|d| *d >= 0) {
            None => return OperationResult::fail("bhkCompressedMeshShape has no Data ref"),
            Some(data) => extract_compressed_mesh(nif, data as usize, havok_sf)
                .map(|m| (m.vertices, m.triangles))
                .map_err(OperationResult::fail),
        },
        other => return OperationResult::fail(format!("Cannot extract geometry from {other}")),
    };
    let (verts, tris) = match geometry {
        Ok(geometry) => geometry,
        Err(failure) => return failure,
    };
    if verts.len() < 3 {
        return OperationResult::fail("Insufficient geometry for conversion");
    }

    match target_type {
        "convex_hull" => match create_convex_shape(nif, &verts, DEFAULT_RADIUS, HAVOK_SCALE) {
            Some(id) => OperationResult::ok(format!("Converted {source_type} -> convex_hull"), vec![id]),
            None => OperationResult::fail("Failed to create convex hull"),
        },
        "mopp" => {
            if tris.is_empty() {
                return OperationResult::fail("MOPP requires triangles");
            }
            match create_mopp_shape(nif, &verts, &tris, RADIUS_SKYRIM, HAVOK_SCALE) {
                Some((a, b, c)) => OperationResult::ok(format!("Converted {source_type} -> mopp"), vec![a, b, c]),
                None => OperationResult::fail("Failed to create MOPP shape"),
            }
        }
        "compressed_mesh" => {
            if tris.is_empty() {
                return OperationResult::fail("Compressed mesh requires triangles");
            }
            match create_compressed_mesh_shape(nif, &verts, &tris, HAVOK_SCALE, 0, RADIUS_SKYRIM) {
                Some((a, b)) => OperationResult::ok(format!("Converted {source_type} -> compressed_mesh"), vec![a, b]),
                None => OperationResult::fail("Failed to create compressed mesh"),
            }
        }
        other => OperationResult::fail(format!("Unknown target shape type: {other}")),
    }
}

