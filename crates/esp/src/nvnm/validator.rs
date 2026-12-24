//! Structural validator for NVNM payloads: a stand-in for counting CK PATHFINDING warnings on FO76->FO4
//! conversion output.
//!
//! Checks a set of navmeshes that load together (typically every NAVM in a plugin):
//!
//! 1. No downfacing normals. Every triangle must wind counter-clockwise viewed from above (worldspace XY).
//!    CK flips them at Finalize; they are flagged, not fixed, to keep output byte-stable.
//! 2. Cross-mesh edge connectivity. When triangles in different meshes share a worldspace edge (quantized as
//!    in `target_write::quantized_edge_point`), some participating mesh needs an `edge_links` row targeting
//!    another participating mesh's object_id (low 24 bits; the master byte is ignored so cross-master refs
//!    still count). Avoids CK's "edge in common but not connected".
//! 3. Navmesh grid coverage. The union of all `navmesh_grid` cell triangle indices (`-1` = no triangle)
//!    must cover `0..triangles.len()`.
//!
//! Island-marker reciprocity is not checked: `NvnmWaypoint` carries no cross-cell reference.

use super::parser::parse_nvnm;
use super::types::{NvnmParent, NvnmPayload, NvnmVertex};
use crate::plugin_runtime::{ParsedItem, ParsedPlugin};
use std::collections::HashMap;

/// One worldspace cell is 4096 game units. Vertices in an exterior NAVM are usually cell-local, so they are
/// shifted by the cell origin before quantizing into a worldspace key (same rule as
/// `target_write::quantized_edge_point`).
const WORLDSPACE_CELL_SIZE: f32 = 4096.0;
const EDGE_POINT_SCALE: f32 = 1024.0;

#[derive(Debug, Clone, PartialEq)]
pub struct ValidationError {
    pub mesh_form_key: String,
    pub kind: ValidationErrorKind,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationErrorKind {
    DownfacingNormal,
    UnconnectedSharedEdge,
    UncoveredTriangleInGrid,
    /// A grid cell does not list every triangle whose XY-AABB overlaps the cell's XY-AABB. FO4 CK's runtime
    /// expects each cell to enumerate every triangle whose AABB touches it so spatial queries don't miss
    /// triangles straddling cell borders. FO76's single-cell-bucket grid triggers PATHFINDING "edge in common
    /// but not connected" warnings; `rebuild_nvnm_grid_fo4` in the conversion crate uses the inclusive-AABB rule.
    GridCellMissingTriangle,
    /// Raised by `validate_plugin_navmeshes` when an NVNM payload fails to parse. Not a structural finding, but
    /// surfaced as an error so callers don't thread parse Results separately.
    NvnmParseError,
}

impl ValidationErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ValidationErrorKind::DownfacingNormal => "downfacing_normal",
            ValidationErrorKind::UnconnectedSharedEdge => "unconnected_shared_edge",
            ValidationErrorKind::UncoveredTriangleInGrid => "uncovered_triangle_in_grid",
            ValidationErrorKind::GridCellMissingTriangle => "grid_cell_missing_triangle",
            ValidationErrorKind::NvnmParseError => "nvnm_parse_error",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ValidationReport {
    pub errors: Vec<ValidationError>,
}

impl ValidationReport {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

pub fn validate_navmesh_set(meshes: &[(String, NvnmPayload)]) -> ValidationReport {
    let mut report = ValidationReport::default();
    for (form_key, payload) in meshes {
        check_downfacing_triangles(form_key, payload, &mut report);
        check_grid_coverage(form_key, payload, &mut report);
    }
    check_cross_mesh_edge_connectivity(meshes, &mut report);
    report
}

/// Builds a `OBJECTID:plugin_name` form key, the same shape `nvnm_validator_form_key` emits, GIL-free so the conversion crate can call it.
fn validator_form_key(raw: u32, masters: &[String], plugin_name: &str) -> String {
    if raw == 0 {
        return "00000000".to_string();
    }
    let index = ((raw >> 24) & 0xFF) as usize;
    let object_id = raw & 0x00FF_FFFF;
    if index == 0xFF {
        return format!("{raw:08X}");
    }
    if index < masters.len() {
        return format!("{object_id:06X}:{}", masters[index]);
    }
    if index == masters.len() {
        return format!("{object_id:06X}:{plugin_name}");
    }
    format!("{raw:08X}")
}

fn collect_payloads<'a>(
    items: &'a [ParsedItem],
    masters: &[String],
    plugin_name: &str,
    out: &mut Vec<(String, NvnmPayload)>,
    parse_failures: &mut Vec<(String, String)>,
) {
    for item in items {
        match item {
            ParsedItem::Record(record) if record.signature.as_str() == "NAVM" => {
                let Some(nvnm) = record
                    .subrecords
                    .iter()
                    .find(|sr| sr.signature.as_str() == "NVNM")
                else {
                    continue;
                };
                // The cross-cell checks below assume FO4's 4096-unit cells; Starfield (v17)
                // meshes are validated by the fo4:starfield navmesh phase instead.
                if nvnm.data.is_empty() || nvnm.data.get(..4) == Some(&super::starfield::STARFIELD_NVNM_VERSION.to_le_bytes()[..]) {
                    continue;
                }
                let form_key = validator_form_key(record.form_id, masters, plugin_name);
                match parse_nvnm(nvnm.data.as_ref()) {
                    Ok(payload) => out.push((form_key, payload)),
                    Err(e) => parse_failures.push((form_key, e.to_string())),
                }
            }
            ParsedItem::Group(group) => {
                collect_payloads(&group.children, masters, plugin_name, out, parse_failures);
            }
            _ => {}
        }
    }
}

/// Walks every NAVM in `plugin` and runs the structural validator across the set. Parse failures come back
/// as `ValidationError` entries (kind `NvnmParseError`) so callers can report them with structural findings.
/// GIL-free.
pub fn validate_plugin_navmeshes(plugin: &ParsedPlugin) -> ValidationReport {
    let mut meshes: Vec<(String, NvnmPayload)> = Vec::new();
    let mut parse_failures: Vec<(String, String)> = Vec::new();
    collect_payloads(
        &plugin.root_items,
        &plugin.header.masters,
        &plugin.plugin_name,
        &mut meshes,
        &mut parse_failures,
    );
    let mut report = validate_navmesh_set(&meshes);
    for (form_key, err) in parse_failures {
        report.errors.push(ValidationError {
            mesh_form_key: form_key,
            kind: ValidationErrorKind::NvnmParseError,
            detail: err,
        });
    }
    report
}

fn check_downfacing_triangles(
    form_key: &str,
    payload: &NvnmPayload,
    report: &mut ValidationReport,
) {
    for (idx, triangle) in payload.triangles.iter().enumerate() {
        let (Some(a), Some(b), Some(c)) = (
            payload.vertices.get(triangle.vertices[0] as usize),
            payload.vertices.get(triangle.vertices[1] as usize),
            payload.vertices.get(triangle.vertices[2] as usize),
        ) else {
            continue;
        };
        let cross_z = projected_cross_z(*a, *b, *c);
        // Exactly zero (degenerate or vertical triangle) is not downfacing: CK's check is "normal.z < 0", and a
        // wall navmesh with zero XY projection isn't a pathing surface.
        if cross_z < 0.0 {
            report.errors.push(ValidationError {
                mesh_form_key: form_key.to_string(),
                kind: ValidationErrorKind::DownfacingNormal,
                detail: format!(
                    "triangle {idx} cross_z={cross_z} (cw from above; flip vertex order to fix)"
                ),
            });
        }
    }
}

fn projected_cross_z(a: NvnmVertex, b: NvnmVertex, c: NvnmVertex) -> f64 {
    let abx = (b.x - a.x) as f64;
    let aby = (b.y - a.y) as f64;
    let acx = (c.x - a.x) as f64;
    let acy = (c.y - a.y) as f64;
    abx * acy - aby * acx
}

fn check_grid_coverage(form_key: &str, payload: &NvnmPayload, report: &mut ValidationReport) {
    if payload.grid.divisor == 0 {
        // No grid emitted, so nothing to cover (CK rebuilds the grid at Finalize).
        return;
    }
    let mut covered = vec![false; payload.triangles.len()];
    for cell in &payload.grid.cells {
        for &idx in &cell.triangle_indices {
            if idx < 0 {
                continue; // -1 sentinel = "no triangle"
            }
            let i = idx as usize;
            if i < covered.len() {
                covered[i] = true;
            }
        }
    }
    let mut missing: Vec<usize> = Vec::new();
    for (i, c) in covered.iter().enumerate() {
        if !c {
            missing.push(i);
        }
    }
    if !missing.is_empty() {
        let preview = missing.iter().take(10).copied().collect::<Vec<_>>();
        report.errors.push(ValidationError {
            mesh_form_key: form_key.to_string(),
            kind: ValidationErrorKind::UncoveredTriangleInGrid,
            detail: format!(
                "{} triangle(s) absent from navmesh_grid cells (first 10: {:?})",
                missing.len(),
                preview
            ),
        });
    }

    check_grid_cell_completeness(form_key, payload, report);
}

/// For every grid cell `c`, verifies that every triangle whose XY-AABB overlaps `c`'s XY-AABB (inclusive on
/// cell boundaries) is present in `c.triangle_indices`. FO4 CK rejects sparse grids (FO76's single-cell
/// bucket rule) at Finalize and re-buckets, leaving the original NAVM with the PATHFINDING "edge in common
/// but not connected" warning.
///
/// Uses the rebuild rule in `conversion::target_write::rebuild_nvnm_grid_fo4`: f32-precision floor, inclusive
/// `..=cmax`. Skips when divisor==0 or grid_size_x/y are non-positive (CK would rebuild the grid itself).
fn check_grid_cell_completeness(
    form_key: &str,
    payload: &NvnmPayload,
    report: &mut ValidationReport,
) {
    let g = &payload.grid;
    if g.divisor == 0 || g.grid_size_x <= 0.0 || g.grid_size_y <= 0.0 {
        return;
    }
    let div = g.divisor as i32;
    let max_cell = div - 1;
    let cell_total = (g.divisor as usize).saturating_mul(g.divisor as usize);
    if g.cells.len() != cell_total {
        return; // structurally malformed; other checks fire
    }

    let mut expected: Vec<Vec<usize>> = vec![Vec::new(); g.cells.len()];
    for (tri_idx, tri) in payload.triangles.iter().enumerate() {
        let (Some(a), Some(b), Some(c)) = (
            payload.vertices.get(tri.vertices[0] as usize),
            payload.vertices.get(tri.vertices[1] as usize),
            payload.vertices.get(tri.vertices[2] as usize),
        ) else {
            continue;
        };
        let xmin = a.x.min(b.x).min(c.x);
        let xmax = a.x.max(b.x).max(c.x);
        let ymin = a.y.min(b.y).min(c.y);
        let ymax = a.y.max(b.y).max(c.y);
        let cx_min = (((xmin - g.bounds_min_x) / g.grid_size_x).floor() as i32).clamp(0, max_cell);
        let cx_max = (((xmax - g.bounds_min_x) / g.grid_size_x).floor() as i32).clamp(0, max_cell);
        let cy_min = (((ymin - g.bounds_min_y) / g.grid_size_y).floor() as i32).clamp(0, max_cell);
        let cy_max = (((ymax - g.bounds_min_y) / g.grid_size_y).floor() as i32).clamp(0, max_cell);
        for cy in cy_min..=cy_max {
            for cx in cx_min..=cx_max {
                let ci = (cy as usize) * (g.divisor as usize) + (cx as usize);
                expected[ci].push(tri_idx);
            }
        }
    }

    // Per cell, find triangles in `expected` missing from `triangle_indices`, ignoring -1 entries (CK
    // sometimes pads short cells with -1).
    let mut total_missing = 0usize;
    let mut sample: Vec<(usize, usize, usize)> = Vec::new(); // (cell, tri, missing count so far)
    for (ci, expect) in expected.iter().enumerate() {
        let cell = &g.cells[ci];
        let mut present = std::collections::HashSet::new();
        for &idx in &cell.triangle_indices {
            if idx >= 0 {
                present.insert(idx as usize);
            }
        }
        for &ti in expect {
            if !present.contains(&ti) {
                total_missing += 1;
                if sample.len() < 5 {
                    sample.push((ci, ti, total_missing));
                }
            }
        }
    }
    if total_missing > 0 {
        let preview: Vec<String> = sample
            .iter()
            .map(|(ci, ti, _)| format!("cell[{ci}] tri[{ti}]"))
            .collect();
        report.errors.push(ValidationError {
            mesh_form_key: form_key.to_string(),
            kind: ValidationErrorKind::GridCellMissingTriangle,
            detail: format!(
                "{total_missing} (cell, triangle) AABB-overlap entries missing from navmesh_grid \
                 (first {}: {})",
                preview.len(),
                preview.join(", ")
            ),
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct EdgePoint {
    x: i64,
    y: i64,
    z: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum ParentKey {
    Interior { cell: u32 },
    Exterior { world: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct GlobalEdgeKey {
    parent: ParentKey,
    a: EdgePoint,
    b: EdgePoint,
}

/// One edge-slot reference within a mesh, with enough info to point back at it for error reporting.
#[derive(Debug, Clone)]
struct EdgeRef {
    mesh_idx: usize,
    triangle: usize,
    slot: u8,
}

fn parent_key(parent: NvnmParent) -> ParentKey {
    match parent {
        NvnmParent::Interior { cell } => ParentKey::Interior { cell },
        NvnmParent::Exterior { world, .. } => ParentKey::Exterior { world },
    }
}

fn exterior_cell_origin(parent: NvnmParent) -> Option<(i16, i16)> {
    match parent {
        NvnmParent::Exterior { grid_x, grid_y, .. } => Some((grid_x, grid_y)),
        NvnmParent::Interior { .. } => None,
    }
}

/// Quantize a vertex to a worldspace integer key, matching
/// `conversion::target_write::quantized_edge_point` so the writer's
/// edge-link keys agree with the validator's.
fn quantize(parent: NvnmParent, vertex: NvnmVertex) -> EdgePoint {
    let (x, y) = if let Some((cell_x, cell_y)) = exterior_cell_origin(parent) {
        if vertex_uses_worldspace_xy((cell_x, cell_y), vertex) {
            (vertex.x, vertex.y)
        } else {
            (
                vertex.x + cell_x as f32 * WORLDSPACE_CELL_SIZE,
                vertex.y + cell_y as f32 * WORLDSPACE_CELL_SIZE,
            )
        }
    } else {
        (vertex.x, vertex.y)
    };
    EdgePoint {
        x: (x * EDGE_POINT_SCALE).round() as i64,
        y: (y * EDGE_POINT_SCALE).round() as i64,
        z: (vertex.z * EDGE_POINT_SCALE).round() as i64,
    }
}

fn vertex_uses_worldspace_xy(cell: (i16, i16), vertex: NvnmVertex) -> bool {
    let (cell_x, cell_y) = cell;
    let origin_x = cell_x as f32 * WORLDSPACE_CELL_SIZE;
    let origin_y = cell_y as f32 * WORLDSPACE_CELL_SIZE;
    (cell_x != 0 && (vertex.x - origin_x).abs() < vertex.x.abs())
        || (cell_y != 0 && (vertex.y - origin_y).abs() < vertex.y.abs())
}

fn triangle_edge_slots(vertices: [u16; 3]) -> [[u16; 2]; 3] {
    [
        [vertices[0], vertices[1]],
        [vertices[1], vertices[2]],
        [vertices[2], vertices[0]],
    ]
}

/// Recovers the 24-bit object_id from a form_key string: `"OBJECTID:plugin_name"` (the shape
/// `nvnm_validator_form_key` emits) or `"FORMID"` (8 hex chars for ESM-master 0xFF or unresolvable refs).
/// Returns the low 24 bits in both shapes.
fn parse_form_key_object_id(form_key: &str) -> Option<u32> {
    let hex = form_key.split(':').next().unwrap_or(form_key);
    let parsed = u32::from_str_radix(hex, 16).ok()?;
    Some(parsed & 0x00FF_FFFF)
}

fn normalized_edge(a: EdgePoint, b: EdgePoint) -> (EdgePoint, EdgePoint) {
    if a <= b { (a, b) } else { (b, a) }
}

fn check_cross_mesh_edge_connectivity(
    meshes: &[(String, NvnmPayload)],
    report: &mut ValidationReport,
) {
    let mut edge_map: HashMap<GlobalEdgeKey, Vec<EdgeRef>> = HashMap::new();
    for (mesh_idx, (_form_key, payload)) in meshes.iter().enumerate() {
        let parent = payload.parent;
        let pkey = parent_key(parent);
        for (tri_idx, triangle) in payload.triangles.iter().enumerate() {
            let slots = triangle_edge_slots(triangle.vertices);
            for (slot, edge) in slots.iter().enumerate() {
                let (Some(va), Some(vb)) = (
                    payload.vertices.get(edge[0] as usize),
                    payload.vertices.get(edge[1] as usize),
                ) else {
                    continue;
                };
                let a = quantize(parent, *va);
                let b = quantize(parent, *vb);
                if a == b {
                    continue; // degenerate edge
                }
                let (a, b) = normalized_edge(a, b);
                let key = GlobalEdgeKey { parent: pkey, a, b };
                edge_map.entry(key).or_default().push(EdgeRef {
                    mesh_idx,
                    triangle: tri_idx,
                    slot: slot as u8,
                });
            }
        }
    }

    // Decode each mesh's form_key into a 24-bit object_id for cross-referencing against edge_link rows. Form
    // keys are either "OBJECTID:plugin" (object_id = first 6 hex chars) or a bare 8-hex form_id with master
    // index 0xFF (object_id = low 24 bits).
    let mesh_object_ids: Vec<Option<u32>> = meshes
        .iter()
        .map(|(form_key, _)| parse_form_key_object_id(form_key))
        .collect();

    // For each edge shared across 2+ different meshes (same worldspace), require at least one row in some
    // participating mesh's edge_links targeting the object_id of another participating mesh. The 11-byte
    // edge_link row is: bytes 0..4 source-side triangle/slot bookkeeping, 4..8 target navmesh form_id (LE u32),
    // 8..10 target triangle (LE i16), 10 target edge slot. Matching on the low 24 bits (object_id) lets
    // cross-master refs that may need rewriting still count as connected.
    for (_key, refs) in &edge_map {
        if refs.len() < 2 {
            continue;
        }
        // Only fire if at least two different meshes touch the same worldspace edge.
        let mut distinct_meshes: Vec<usize> = refs.iter().map(|r| r.mesh_idx).collect();
        distinct_meshes.sort_unstable();
        distinct_meshes.dedup();
        if distinct_meshes.len() < 2 {
            continue;
        }
        // Object_ids of the OTHER participating meshes for each mesh's edge_links scan: a row in mesh A targeting
        // B satisfies the A<->B shared edge.
        let participant_object_ids: Vec<u32> = distinct_meshes
            .iter()
            .filter_map(|&mi| mesh_object_ids[mi])
            .collect();
        let any_connected = distinct_meshes.iter().any(|&mi| {
            let (_, payload) = &meshes[mi];
            let self_object_id = mesh_object_ids[mi];
            payload.edge_links.iter().any(|link| {
                let target_form_id = u32::from_le_bytes(link.row[4..8].try_into().unwrap());
                let target_object_id = target_form_id & 0x00FF_FFFF;
                participant_object_ids
                    .iter()
                    .any(|&oid| oid == target_object_id && Some(oid) != self_object_id)
            })
        });
        if any_connected {
            continue;
        }
        // None of the meshes meeting at this edge have any edge_links: flag every participating mesh once.
        for &mi in &distinct_meshes {
            let (form_key, _) = &meshes[mi];
            let r = refs.iter().find(|r| r.mesh_idx == mi).unwrap();
            report.errors.push(ValidationError {
                mesh_form_key: form_key.clone(),
                kind: ValidationErrorKind::UnconnectedSharedEdge,
                detail: format!(
                    "triangle {} edge slot {} shared with {} other mesh(es), \
                     and no participating mesh has any edge_links rows",
                    r.triangle,
                    r.slot,
                    distinct_meshes.len() - 1
                ),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nvnm::types::{NvnmGrid, NvnmGridCell, NvnmTriangle};

    fn blank_payload(parent: NvnmParent) -> NvnmPayload {
        NvnmPayload {
            version: 15,
            flags: 0,
            parent,
            vertices: vec![],
            triangles: vec![],
            edge_links: vec![],
            door_refs: vec![],
            cover_array: vec![],
            cover_triangle_mappings: vec![],
            waypoints: vec![],
            grid: NvnmGrid::default(),
        }
    }

    fn triangle(v: [u16; 3]) -> NvnmTriangle {
        NvnmTriangle {
            vertices: v,
            links: [-1, -1, -1],
            cover_marker: [0; 9],
            flags: 0,
        }
    }

    #[test]
    fn validator_flags_downfacing_triangle() {
        let mut p = blank_payload(NvnmParent::Interior { cell: 0 });
        p.vertices = vec![
            NvnmVertex {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 1.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 0.0,
                y: -1.0,
                z: 0.0,
            }, // clockwise from above
        ];
        p.triangles = vec![triangle([0, 1, 2])];
        let report = validate_navmesh_set(&[("test:1".into(), p)]);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].kind, ValidationErrorKind::DownfacingNormal);
    }

    #[test]
    fn validator_passes_clean_ccw_triangle() {
        let mut p = blank_payload(NvnmParent::Interior { cell: 0 });
        p.vertices = vec![
            NvnmVertex {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 1.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 0.0,
                y: 1.0,
                z: 0.0,
            }, // CCW from above
        ];
        p.triangles = vec![triangle([0, 1, 2])];
        p.grid = NvnmGrid {
            divisor: 1,
            grid_size_x: 1.0,
            grid_size_y: 1.0,
            bounds_min_x: 0.0,
            bounds_min_y: 0.0,
            bounds_min_z: 0.0,
            bounds_max_x: 1.0,
            bounds_max_y: 1.0,
            bounds_max_z: 0.0,
            cells: vec![NvnmGridCell {
                triangle_indices: vec![0],
            }],
        };
        let report = validate_navmesh_set(&[("test:1".into(), p)]);
        assert!(
            report.is_ok(),
            "expected clean mesh to pass; got {:?}",
            report.errors
        );
    }

    #[test]
    fn validator_flags_uncovered_triangle_in_grid() {
        let mut p = blank_payload(NvnmParent::Interior { cell: 0 });
        p.vertices = vec![
            NvnmVertex {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 1.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 0.0,
                y: 1.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 1.0,
                y: 1.0,
                z: 0.0,
            },
        ];
        p.triangles = vec![triangle([0, 1, 2]), triangle([1, 3, 2])];
        p.grid = NvnmGrid {
            divisor: 1,
            grid_size_x: 1.0,
            grid_size_y: 1.0,
            bounds_min_x: 0.0,
            bounds_min_y: 0.0,
            bounds_min_z: 0.0,
            bounds_max_x: 1.0,
            bounds_max_y: 1.0,
            bounds_max_z: 0.0,
            cells: vec![NvnmGridCell {
                triangle_indices: vec![0, -1],
            }],
        };
        let report = validate_navmesh_set(&[("test:1".into(), p)]);
        // Triangle 1 absent from any cell triggers UncoveredTriangleInGrid; it also triggers
        // GridCellMissingTriangle (per-cell completeness) because its AABB (1,0)-(1,1) overlaps cell 0 too. Filter
        // to the kind this test targets.
        let uncovered: Vec<_> = report
            .errors
            .iter()
            .filter(|e| e.kind == ValidationErrorKind::UncoveredTriangleInGrid)
            .collect();
        assert_eq!(uncovered.len(), 1);
    }

    #[test]
    fn validator_flags_grid_cell_missing_triangle_under_aabb_rule() {
        // divisor=2, bounds (0,0)-(100,100), grid_size=(50,50). Triangle AABB = (10,10)-(60,60) overlaps all 4
        // cells. Cell (0,0) lists triangle 0; the other 3 cells are empty, so expect 3 GridCellMissingTriangle
        // entries.
        let mut p = blank_payload(NvnmParent::Interior { cell: 0 });
        p.vertices = vec![
            NvnmVertex {
                x: 10.0,
                y: 10.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 60.0,
                y: 10.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 10.0,
                y: 60.0,
                z: 0.0,
            },
        ];
        p.triangles = vec![triangle([0, 1, 2])];
        p.grid = NvnmGrid {
            divisor: 2,
            grid_size_x: 50.0,
            grid_size_y: 50.0,
            bounds_min_x: 0.0,
            bounds_min_y: 0.0,
            bounds_min_z: 0.0,
            bounds_max_x: 100.0,
            bounds_max_y: 100.0,
            bounds_max_z: 0.0,
            cells: vec![
                NvnmGridCell {
                    triangle_indices: vec![0],
                },
                NvnmGridCell {
                    triangle_indices: vec![],
                },
                NvnmGridCell {
                    triangle_indices: vec![],
                },
                NvnmGridCell {
                    triangle_indices: vec![],
                },
            ],
        };
        let report = validate_navmesh_set(&[("test:1".into(), p)]);
        let missing: Vec<_> = report
            .errors
            .iter()
            .filter(|e| e.kind == ValidationErrorKind::GridCellMissingTriangle)
            .collect();
        assert_eq!(
            missing.len(),
            1,
            "expected one aggregated GridCellMissingTriangle error per mesh, got {:?}",
            report.errors
        );
        assert!(
            missing[0].detail.starts_with("3 "),
            "expected 3 missing entries, got: {}",
            missing[0].detail
        );
        assert!(
            !missing[0].detail.contains("cell[0] tri[0]"),
            "cell[0] should not be in the missing list: {}",
            missing[0].detail
        );
    }

    /// Builds an edge_link row whose target form_id resolves to `object_id` (master index 0x01, arbitrary).
    /// Triangle and slot are placeholders; the validator only inspects bytes 4..8.
    fn edge_link_targeting(object_id: u32) -> crate::nvnm::types::NvnmEdgeLink {
        let form_id: u32 = 0x0100_0000 | (object_id & 0x00FF_FFFF);
        let mut row = [0u8; 11];
        row[4..8].copy_from_slice(&form_id.to_le_bytes());
        crate::nvnm::types::NvnmEdgeLink { row }
    }

    #[test]
    fn validator_shared_edge_with_edge_links_passes() {
        let mut a = blank_payload(NvnmParent::Exterior {
            world: 0xABCD,
            grid_x: 0,
            grid_y: 0,
        });
        a.vertices = vec![
            NvnmVertex {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 1.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 0.0,
                y: 1.0,
                z: 0.0,
            },
        ];
        a.triangles = vec![triangle([0, 1, 2])];
        a.edge_links = vec![edge_link_targeting(0x000002)];

        let mut b = blank_payload(NvnmParent::Exterior {
            world: 0xABCD,
            grid_x: 0,
            grid_y: 0,
        });
        b.vertices = vec![
            NvnmVertex {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 1.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 0.5,
                y: -1.0,
                z: 0.0,
            },
        ];
        b.triangles = vec![triangle([0, 2, 1])];

        let report =
            validate_navmesh_set(&[("000001:test.esp".into(), a), ("000002:test.esp".into(), b)]);
        let cross_edge_errors: Vec<_> = report
            .errors
            .iter()
            .filter(|e| e.kind == ValidationErrorKind::UnconnectedSharedEdge)
            .collect();
        assert!(
            cross_edge_errors.is_empty(),
            "shared edge with edge_links rows should be accepted; got {:?}",
            cross_edge_errors
        );
    }

    #[test]
    fn validator_flags_edge_link_targeting_wrong_mesh() {
        // A and B share a worldspace edge. A has one edge_link, but it targets mesh C (object_id 0x000099), not B,
        // and B has none. The validator must flag the A<->B edge as unconnected: a coarse "edge_links non-empty"
        // check would let A's link to C satisfy it, so the row must be decoded.
        let mut a = blank_payload(NvnmParent::Exterior {
            world: 0xABCD,
            grid_x: 0,
            grid_y: 0,
        });
        a.vertices = vec![
            NvnmVertex {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 1.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 0.0,
                y: 1.0,
                z: 0.0,
            },
        ];
        a.triangles = vec![triangle([0, 1, 2])];
        a.edge_links = vec![edge_link_targeting(0x000099)]; // points at C, not B

        let mut b = blank_payload(NvnmParent::Exterior {
            world: 0xABCD,
            grid_x: 0,
            grid_y: 0,
        });
        b.vertices = vec![
            NvnmVertex {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 1.0,
                y: 0.0,
                z: 0.0,
            },
            NvnmVertex {
                x: 0.5,
                y: -1.0,
                z: 0.0,
            },
        ];
        b.triangles = vec![triangle([0, 2, 1])];

        let report =
            validate_navmesh_set(&[("000001:test.esp".into(), a), ("000002:test.esp".into(), b)]);
        let cross_edge_errors: Vec<_> = report
            .errors
            .iter()
            .filter(|e| e.kind == ValidationErrorKind::UnconnectedSharedEdge)
            .collect();
        assert!(
            !cross_edge_errors.is_empty(),
            "expected UnconnectedSharedEdge: A's edge_link targets C (0x000099), \
             not B (0x000002); got errors {:?}",
            report.errors
        );
    }
}
