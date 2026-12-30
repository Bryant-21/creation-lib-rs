//! `TerminalMenu::InitMenu` attaches the menu's offscreen render to the geometry named exactly `Screen:0`, sampled through
//! its UVs (vanilla's uses `Materials\Interface\PipScreenTerminals.BGSM`, `u` to the viewer's right, `v` downwards).
//!
//! The legacy models have no such shape: their screen is a curved glass facing root +X (FO4's terminals face −Y). The fit
//! lays a flat `Screen:0` quad over the glass's rim and hides the glass and the glowing overlays on it. A console's screen
//! lies back in a deep opening, where a flat quad leaves a gap at the top: its `Screen:0` is the glass itself.

use crate::model::{NifFile, NifValue};
use crate::operations::access::{string_field, triangle_indices, triangle_value, vec3_value, vertex_positions};
use crate::operations::nif_file_ext::Transform;

pub const SCREEN_SHAPE: &str = "Screen:0";
pub const SCREEN_MATERIAL: &str = "Materials\\Interface\\PipScreenTerminals.BGSM";
/// How far the quad sits in front of the glass's rim (game units).
const FRONT_GAP: f64 = 0.1;
const APP_CULLED: u64 = 1;

#[derive(Debug, Clone)]
pub struct TerminalScreen {
    pub glass: String,
    pub centre: [f64; 3],
    pub normal: [f64; 3],
    pub width: f64,
    pub height: f64,
}

fn model_stem(path: &str) -> String {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    lower.rsplit('/').next().unwrap_or(&lower).trim_end_matches(".nif").to_string()
}

/// Which of vanilla's furniture animations a terminal uses. The first-person camera, relative to the
/// marker, is (0, 30, 79.4) for `DeskTerminal` and `DeskTerminalWithChair` alike and (0, 11.2, 115.8)
/// for `WallTerminal`; `FurnitureForce1stPerson` hides the body, so sitting or standing changes nothing seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalPose {
    Desk,
    Wall,
}

const DESK_FORWARD: f32 = 55.16;
const DESK_UP: f32 = 79.24;
const WALL_FORWARD: f32 = 46.26;
const WALL_UP: f32 = 115.56;

impl TerminalPose {
    /// Forward and up from vanilla's marker to its `Screen:0` centre (`TerminalOn.nif`, `TerminalWall01.nif`).
    const fn marker_to_screen(self) -> (f32, f32) {
        match self {
            TerminalPose::Desk => (DESK_FORWARD, DESK_UP),
            TerminalPose::Wall => (WALL_FORWARD, WALL_UP),
        }
    }
}

/// Where the fit leaves `Screen:0` in each source model a TERM uses: stem, root-space centre, horizontal outward normal, pose.
const SCREENS: [(&str, [f32; 3], [f32; 2], TerminalPose); 11] = [
    ("terminaldesk01", [3.83, 0.02, 23.36], [1.0, 0.0], TerminalPose::Desk),
    ("terminaldeskr01", [3.83, 0.02, 23.36], [1.0, 0.0], TerminalPose::Desk),
    ("nvdlc01_terminaldesk01", [3.83, 0.02, 23.36], [1.0, 0.0], TerminalPose::Desk),
    // Consoles with the screen at desk height, as vanilla's own TerminalConsoleOn.
    ("mainframe01", [79.56, -17.46, 70.36], [1.0, 0.0], TerminalPose::Desk),
    ("mainframe01off", [79.56, -17.46, 70.36], [1.0, 0.0], TerminalPose::Desk),
    ("terminal01", [36.02, 0.65, 4.76], [0.981, -0.196], TerminalPose::Wall),
    ("terminal02", [35.2, 0.59, 13.11], [0.98, -0.201], TerminalPose::Wall),
    ("mq05openterminal", [35.2, 0.59, 13.11], [0.98, -0.201], TerminalPose::Wall),
    ("vcontrolpanel04", [16.57, -0.06, 35.22], [1.0, 0.0], TerminalPose::Wall),
    ("nvdlc03controlpanel04blue", [16.57, -0.06, 35.22], [1.0, 0.0], TerminalPose::Wall),
    ("dlc03crlmainframeterminal01", [-0.01, -74.75, 101.94], [0.0, -1.0], TerminalPose::Wall),
];

/// The consoles whose screen lies back: stem, root-space centre, outward normal, height. The game's terminal camera looks
/// level; FusionFramework's `LegacyTerminals` turns it down by the tilt of the `Screen:0` node, so the marker puts it
/// straight over the screen.
const LYING_SCREENS: [(&str, [f32; 3], [f32; 3], f32); 2] = [
    ("planetariumcontroldeskcontrols", [755.5, 10.26, 284.12], [0.61, 0.0, 0.79], 16.3),
    ("voverseerterminal01", [-290.5, 34.05, 54.97], [0.7, 0.0, 0.71], 22.3),
];
/// The desk pose's camera from the marker, measured from a screenshot of the overseer's console in game.
const DESK_CAMERA: (f32, f32) = (24.0, 79.9);
/// Leaves the button hints free below the screen, at the 41 degrees the terminal view is high.
const LYING_DISTANCE_PER_HEIGHT: f32 = 2.1;

/// `SNAM`'s x, y, z and heading for a TERM: vanilla's marker-to-screen offset applied to this model's screen, so the
/// animation's camera frames it as it does vanilla's. Legacy models have their origin at the base or mid-model, where
/// FO4's is on the floor.
pub fn furniture_marker(model: &str) -> (TerminalPose, [f32; 4]) {
    let stem = model_stem(model);
    if let Some(&(_, centre, [nx, ny, nz], height)) = LYING_SCREENS.iter().find(|row| row.0 == stem) {
        let (level, distance) = (nx.hypot(ny), height * LYING_DISTANCE_PER_HEIGHT);
        let forward = distance + DESK_CAMERA.0 / level;
        return (TerminalPose::Desk, [centre[0] + nx * forward, centre[1] + ny * forward, centre[2] + nz * distance - DESK_CAMERA.1, (-nx).atan2(-ny)]);
    }
    let fallback = if stem.contains("desk") { "terminaldesk01" } else { "terminal01" };
    let (_, centre, normal, pose) = *SCREENS.iter().find(|row| row.0 == stem).or_else(|| SCREENS.iter().find(|row| row.0 == fallback)).expect("fallback rows exist");
    let (forward, up) = pose.marker_to_screen();
    (pose, [centre[0] + normal[0] * forward, centre[1] + normal[1] * forward, centre[2] - up, (-normal[0]).atan2(-normal[1])])
}

/// Source models a TERM uses that get the screen: the terminals, plus the consoles TERMs borrow.
/// Camp McCarran's "terminals" are the airport's buildings.
pub fn is_legacy_terminal_model(path: &str) -> bool {
    let stem = model_stem(path);
    let stem = stem.as_str();
    (stem.contains("terminal") && !stem.contains("interface") && !stem.contains("mccarran"))
        || matches!(stem, "vcontrolpanel04" | "nvdlc03controlpanel04blue" | "mainframe01" | "mainframe01off" | "planetariumcontroldeskcontrols")
}

fn name_of(nif: &NifFile, id: usize) -> String {
    match nif.blocks[id].get_field("Name") {
        Some(NifValue::String(name)) => name.trim_end_matches('\0').to_string(),
        _ => String::new(),
    }
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn unit(a: [f64; 3]) -> Option<[f64; 3]> {
    let n = dot(a, a).sqrt();
    (n > 1e-9).then(|| [a[0] / n, a[1] / n, a[2] / n])
}
fn along(axes: [([f64; 3], f64); 3]) -> [f64; 3] {
    let mut p = [0.0; 3];
    for (axis, t) in axes {
        for k in 0..3 {
            p[k] += axis[k] * t;
        }
    }
    p
}

/// A shape's points in root space (the engine replaces the root's own transform with the reference's).
fn root_points(nif: &NifFile, id: usize) -> Vec<[f64; 3]> {
    let to_root = crate::legacy_pipboy::inverse(&Transform::from_block(&nif.blocks[0])).compose(&nif.world_transform(id));
    vertex_positions(&nif.blocks[id]).unwrap_or_default().iter().map(|p| to_root.apply([p[0] as f64, p[1] as f64, p[2] as f64])).collect()
}

#[derive(Clone, Copy)]
struct Plane {
    normal: [f64; 3],
    right: [f64; 3],
    up: [f64; 3],
    /// Extents along right, up, normal.
    lo: [f64; 3],
    hi: [f64; 3],
}

impl Plane {
    fn extent(&self, k: usize) -> f64 {
        self.hi[k] - self.lo[k]
    }
}

type Triangle = [usize; 3];

fn shape_triangles(nif: &NifFile, id: usize) -> Vec<Triangle> {
    triangle_indices(&nif.blocks[id]).unwrap_or_default().into_iter().map(|t| t.map(|i| i as usize)).collect()
}

/// A shape's triangles by separate pane: the overseer's console has both its terminals in one shape.
fn panes(points: &[[f64; 3]], triangles: &[Triangle]) -> Vec<Vec<Triangle>> {
    fn root(joined: &[usize], mut i: usize) -> usize {
        while joined[i] != i {
            i = joined[i];
        }
        i
    }
    let mut first_at = std::collections::HashMap::new();
    let mut joined: Vec<usize> = points.iter().enumerate().map(|(i, p)| *first_at.entry(p.map(|v| (v * 100.0).round() as i64)).or_insert(i)).collect();
    let triangles: Vec<&Triangle> = triangles.iter().filter(|t| t.iter().all(|&i| i < points.len())).collect();
    for t in &triangles {
        let a = root(&joined, t[0]);
        for &corner in &t[1..] {
            let b = root(&joined, corner);
            joined[b] = a;
        }
    }
    let mut panes = std::collections::BTreeMap::<usize, Vec<Triangle>>::new();
    for t in triangles {
        panes.entry(root(&joined, t[0])).or_default().push(*t);
    }
    panes.into_values().collect()
}

fn plane_of(nif: &NifFile, id: usize) -> Option<Plane> {
    plane_of_faces(&root_points(nif, id), &shape_triangles(nif, id))
}

/// The faces' common facing (area-weighted, turned to +X) and the extents of those that look that way
/// (a CRT glass also has the rim around its face).
fn plane_of_faces(points: &[[f64; 3]], triangles: &[Triangle]) -> Option<Plane> {
    let faces: Vec<([f64; 3], Triangle)> = triangles
        .iter()
        .filter_map(|&i| {
            let [Some(a), Some(b), Some(c)] = i.map(|i| points.get(i).copied()) else { return None };
            let n = cross(sub(b, a), sub(c, a));
            // A double-sided glass's back faces would cancel its front ones.
            Some((if n[0] < 0.0 { [-n[0], -n[1], -n[2]] } else { n }, i))
        })
        .collect();
    let normal = unit(faces.iter().fold([0.0; 3], |s, (n, _)| [s[0] + n[0], s[1] + n[1], s[2] + n[2]]))?;
    let up = unit(sub([0.0, 0.0, 1.0], [normal[0] * normal[2], normal[1] * normal[2], normal[2] * normal[2]]))?;
    let right = cross(up, normal);
    let (mut lo, mut hi) = ([f64::MAX; 3], [f64::MIN; 3]);
    for (_, corners) in faces.iter().filter(|(n, _)| unit(*n).is_some_and(|u| dot(u, normal) > 0.8)) {
        for p in corners.map(|i| points[i]) {
            for (k, axis) in [right, up, normal].into_iter().enumerate() {
                lo[k] = lo[k].min(dot(p, axis));
                hi[k] = hi[k].max(dot(p, axis));
            }
        }
    }
    (lo[0] <= hi[0]).then_some(Plane { normal, right, up, lo, hi })
}

fn is_effect(nif: &NifFile, id: usize) -> bool {
    nif.ref_index(id, "Shader Property").is_some_and(|s| nif.blocks[s].type_name == "BSEffectShaderProperty")
}

/// FO3/FNV's terminal glass. The other glowing glass a console may carry is its monitors and lamps.
fn is_terminal_glass(nif: &NifFile, id: usize) -> bool {
    is_effect(nif, id) && nif.ref_index(id, "Shader Property").is_some_and(|s| string_field(&nif.blocks[s], "Source Texture").to_ascii_lowercase().contains("terminalscreen"))
}

fn named_screen(nif: &NifFile, id: usize, parents: &std::collections::HashMap<usize, usize>) -> bool {
    let mut at = Some(id);
    while let Some(current) = at {
        if name_of(nif, current).to_ascii_lowercase().contains("screen") {
            return true;
        }
        at = parents.get(&current).copied().filter(|&p| p != current);
    }
    false
}

struct Glass {
    shape: usize,
    pane: Vec<Triangle>,
    plane: Plane,
}

/// The screen glass: a pane facing +X, flat for its size; a `screen`-named shape's first, then a terminal's, then a
/// glowing (effect-shader) one, then the largest, then the one nearest the middle. Without one, any facing (some
/// consoles have their text panels on the +Y end).
fn find_glass(nif: &NifFile) -> Option<Glass> {
    find_glass_facing(nif, 0.6).or_else(|| find_glass_facing(nif, f64::MIN))
}

fn find_glass_facing(nif: &NifFile, min_forward: f64) -> Option<Glass> {
    let parents = nif.parent_map();
    let rank = |g: &Glass| {
        let p = &g.plane;
        let kind = (named_screen(nif, g.shape, &parents), is_terminal_glass(nif, g.shape), is_effect(nif, g.shape));
        (kind, (p.extent(0) * p.extent(1)).round() as i64, -((p.lo[0] + p.hi[0]).abs().round() as i64))
    };
    (0..nif.blocks.len())
        .filter(|&id| nif.blocks[id].type_name == "BSTriShape")
        .flat_map(|shape| {
            let (points, triangles) = (root_points(nif, shape), shape_triangles(nif, shape));
            // A named screen is one screen, with whatever else its shape holds.
            let split = is_terminal_glass(nif, shape) && !named_screen(nif, shape, &parents);
            let panes = if split { panes(&points, &triangles) } else { vec![triangles] };
            panes.into_iter().filter_map(move |pane| plane_of_faces(&points, &pane).map(|plane| Glass { shape, pane, plane }))
        })
        .filter(|Glass { shape, plane: p, .. }| {
            // A named CRT glass bulges more than the flat glow panels a console may carry.
            let flatness = if named_screen(nif, *shape, &parents) { 0.4 } else { 0.25 };
            p.normal[0] > min_forward && p.extent(0).min(p.extent(1)) > 4.0 && p.extent(2) < flatness * p.extent(0).min(p.extent(1))
        })
        .max_by_key(rank)
}

/// Takes the glass away (its shape app-culled, or the pane cut from a shape with more of them) and app-culls every
/// glowing shape facing the same way whose centre lies on the screen.
fn hide_screen_overlays(nif: &mut NifFile, Glass { shape: glass, pane, plane: screen }: &Glass) {
    let on_screen = |p: &Plane| {
        let centre = along([(p.right, (p.lo[0] + p.hi[0]) / 2.0), (p.up, (p.lo[1] + p.hi[1]) / 2.0), (p.normal, (p.lo[2] + p.hi[2]) / 2.0)]);
        let inside = |axis: [f64; 3], k: usize| (screen.lo[k]..=screen.hi[k]).contains(&dot(centre, axis));
        dot(p.normal, screen.normal) > 0.95 && inside(screen.right, 0) && inside(screen.up, 1)
    };
    let mut overlays: Vec<usize> = (0..nif.blocks.len())
        .filter(|id| id != glass && nif.blocks[*id].type_name == "BSTriShape" && is_effect(nif, *id) && plane_of(nif, *id).is_some_and(|p| on_screen(&p)))
        .collect();
    let others: Vec<NifValue> = shape_triangles(nif, *glass).iter().filter(|t| !pane.contains(t)).map(|t| triangle_value(t.map(|i| i as i64))).collect();
    if others.is_empty() {
        overlays.push(*glass);
    } else {
        nif.blocks[*glass].set_field("Num Triangles", NifValue::UInt(others.len() as u64));
        nif.blocks[*glass].set_field("Triangles", NifValue::Array(others));
    }
    for id in overlays {
        let flags = match nif.blocks[id].get_field("Flags") {
            Some(NifValue::UInt(v)) => *v,
            Some(NifValue::Int(v)) => *v as u64,
            _ => 0,
        };
        nif.blocks[id].set_field("Flags", NifValue::UInt(flags | APP_CULLED));
    }
}

fn set_vec3(vertex: &mut indexmap::IndexMap<String, NifValue>, key: &str, v: [f64; 3]) {
    if vertex.contains_key(key) {
        vertex.insert(key.into(), vec3_value(v));
    }
}

/// `None` when the model already has a `Screen:0`, or has no glass or no lit shape to template the quad on.
pub fn fit_legacy_terminal(nif: &mut NifFile) -> Option<TerminalScreen> {
    if (0..nif.blocks.len()).any(|id| name_of(nif, id) == SCREEN_SHAPE) {
        return None;
    }
    let glass = find_glass(nif)?;
    let Plane { normal, right, up, lo, hi } = glass.plane;
    let template = (0..nif.blocks.len()).find(|&id| {
        nif.blocks[id].type_name == "BSTriShape"
            && nif.ref_index(id, "Skin").is_none()
            && nif.ref_index(id, "Shader Property").is_some_and(|s| nif.blocks[s].type_name == "BSLightingShaderProperty")
    })?;
    let snapshot = nif.clone();
    let screen = *crate::operations::copy::copy_blocks(&snapshot, &[template], nif, Some(0)).get(&template)?;
    let Some(NifValue::Array(vertices)) = nif.blocks[screen].get_field("Vertex Data") else { return None };
    let Some(NifValue::Struct(model)) = vertices.first().cloned() else { return None };

    let depth = lo[2] + FRONT_GAP;
    let mid = |k: usize| (lo[k] + hi[k]) / 2.0;
    let centre = along([(right, mid(0)), (up, mid(1)), (normal, depth)]);
    let points = root_points(nif, glass.shape);
    let own_glass = glass.pane.len() < shape_triangles(nif, glass.shape).len();
    hide_screen_overlays(nif, &glass);
    // Vanilla's u runs right and v down.
    let (corners, triangles, local, [facing, across, above]) = if own_glass {
        let mut used: Vec<usize> = glass.pane.iter().flatten().copied().collect();
        used.sort_unstable();
        used.dedup();
        let corners = used
            .iter()
            .map(|&i| {
                let [r, u, n] = [right, up, normal].map(|axis| dot(sub(points[i], centre), axis));
                ([n, r, u], [0.5 + r / (hi[0] - lo[0]), 0.5 - u / (hi[1] - lo[1])])
            })
            .collect();
        let triangles = glass.pane.iter().map(|t| triangle_value(t.map(|i| used.binary_search(&i).unwrap() as i64))).collect();
        // The node's own axes are the normal, right and up: its tilt is the screen's.
        let local = [0, 1, 2].map(|k| [normal[k], right[k], up[k], centre[k]]);
        (corners, triangles, [local[0], local[1], local[2], [0.0, 0.0, 0.0, 1.0]], [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]])
    } else {
        let corner = |r: f64, u: f64| along([(right, r), (up, u), (normal, depth)]);
        // Top-left, top-right, bottom-right, bottom-left.
        let corners = vec![(corner(lo[0], hi[1]), [0.0, 0.0]), (corner(hi[0], hi[1]), [1.0, 0.0]), (corner(hi[0], lo[1]), [1.0, 1.0]), (corner(lo[0], lo[1]), [0.0, 1.0])];
        let identity = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
        (corners, vec![triangle_value([0, 3, 2]), triangle_value([0, 2, 1])], identity, [normal, right, up])
    };
    let down = [-above[0], -above[1], -above[2]];
    let vertex_data: Vec<NifValue> = corners
        .iter()
        .map(|(p, uv)| {
            let mut v = model.clone();
            set_vec3(&mut v, "Vertex", *p);
            set_vec3(&mut v, "Normal", facing);
            set_vec3(&mut v, "Tangent", across);
            for (key, value) in ["Bitangent X", "Bitangent Y", "Bitangent Z"].into_iter().zip(down) {
                if v.contains_key(key) {
                    v.insert(key.into(), NifValue::Float(value));
                }
            }
            v.insert("UV".into(), NifValue::Struct([("u".to_string(), NifValue::Float(uv[0])), ("v".to_string(), NifValue::Float(uv[1]))].into_iter().collect()));
            NifValue::Struct(v)
        })
        .collect();

    let block = &mut nif.blocks[screen];
    block.set_field("Name", NifValue::String(SCREEN_SHAPE.into()));
    block.set_field("Num Vertices", NifValue::UInt(vertex_data.len() as u64));
    block.set_field("Vertex Data", NifValue::Array(vertex_data));
    block.set_field("Num Triangles", NifValue::UInt(triangles.len() as u64));
    block.set_field("Triangles", NifValue::Array(triangles));
    block.set_field("Controller", NifValue::Ref(-1));
    crate::skeleton_repose::set_local(block, &local);
    block.set_field("Scale", NifValue::Float(1.0));
    crate::operations::mesh::update_bounds(nif, Some(screen));
    let shader = nif.ref_index(screen, "Shader Property")?;
    nif.blocks[shader].set_field("Name", NifValue::String(SCREEN_MATERIAL.into()));
    nif.blocks[shader].set_field("Controller", NifValue::Ref(-1));

    Some(TerminalScreen {
        glass: name_of(nif, glass.shape),
        centre,
        normal,
        width: hi[0] - lo[0],
        height: hi[1] - lo[1],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_markers_put_the_user_in_front_of_the_screen() {
        let (pose, [x, y, z, heading]) = furniture_marker("Terminals\\TerminalDesk01.NIF");
        assert_eq!(pose, TerminalPose::Desk);
        assert!((x - 58.99).abs() < 0.1 && y.abs() < 0.1 && (z + 55.88).abs() < 0.1, "{x} {y} {z}");
        assert!((heading + std::f32::consts::FRAC_PI_2).abs() < 0.01, "{heading}");
        assert_eq!(furniture_marker("nvdlc99\\NewDeskTerminal.nif").1, furniture_marker("terminals\\terminaldesk01.nif").1);
        assert_eq!(furniture_marker("nvdlc99\\NewTerminal.nif").1, furniture_marker("terminals\\terminal01.nif").1);
    }

    /// Upright glass facing +X: a quad per `[x, y0, y1, z0, z1]`, lit unless it has a glow texture.
    fn add_glass(nif: &mut NifFile, name: &str, glow: Option<&str>, quads: &[[f64; 5]]) -> usize {
        let shader = nif.add_block(if glow.is_some() { "BSEffectShaderProperty" } else { "BSLightingShaderProperty" }, None);
        if let Some(texture) = glow {
            nif.blocks[shader].set_field("Source Texture", NifValue::String(texture.into()));
        }
        let shape = nif.add_block("BSTriShape", None);
        let corners = quads.iter().flat_map(|&[x, y0, y1, z0, z1]| [[x, y0, z0], [x, y1, z0], [x, y1, z1], [x, y0, z1]]);
        let vertices: Vec<NifValue> = corners.map(|p| NifValue::Struct([("Vertex".to_string(), vec3_value(p))].into_iter().collect())).collect();
        let triangles: Vec<NifValue> = (0..quads.len() as i64).flat_map(|q| [[0, 1, 2], [0, 2, 3]].map(|t| triangle_value(t.map(|i| i + 4 * q)))).collect();
        let block = &mut nif.blocks[shape];
        crate::skeleton_repose::set_local(block, &[[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]]);
        block.set_field("Name", NifValue::String(name.into()));
        block.set_field("Scale", NifValue::Float(1.0));
        block.set_field("Flags", NifValue::UInt(14));
        block.set_field("Num Vertices", NifValue::UInt(vertices.len() as u64));
        block.set_field("Vertex Data", NifValue::Array(vertices));
        block.set_field("Num Triangles", NifValue::UInt(triangles.len() as u64));
        block.set_field("Triangles", NifValue::Array(triangles));
        block.set_field("Skin", NifValue::Ref(-1));
        block.set_field("Shader Property", NifValue::Ref(shader as i32));
        shape
    }

    #[test]
    fn the_overseers_console_gets_the_screen_on_its_desk_terminal() {
        let mut nif = NifFile::new("fo4");
        let housing = add_glass(&mut nif, "Housing", None, &[[-303.0, -25.0, 88.0, 40.0, 152.0]]);
        let monitors = add_glass(&mut nif, "VMonitorBank:2", Some("textures\\fo3\\VControlPanelsScreen01.dds"), &[[-302.0, -12.0, 76.0, 78.0, 144.0]]);
        let terminals = add_glass(&mut nif, "VOverseerTerminal01:1", Some("textures\\fo3\\terminals\\TerminalScreen01.dds"), &[[-290.0, 55.0, 82.0, 47.0, 65.0], [-290.0, 20.0, 47.0, 47.0, 65.0]]);
        let children = [housing, monitors, terminals].map(|id| NifValue::Ref(id as i32)).to_vec();
        nif.blocks[0].set_field("Num Children", NifValue::UInt(3));
        nif.blocks[0].set_field("Children", NifValue::Array(children));

        let screen = fit_legacy_terminal(&mut nif).unwrap();

        assert_eq!(screen.glass, "VOverseerTerminal01:1");
        assert!((screen.centre[1] - 33.5).abs() < 0.1 && (screen.width - 27.0).abs() < 0.1, "{screen:?}");
        for lit in [monitors, terminals] {
            assert!(matches!(nif.blocks[lit].get_field("Flags"), Some(NifValue::UInt(14))));
        }
        assert_eq!(shape_triangles(&nif, terminals), [[0, 1, 2], [0, 2, 3]], "the other terminal's pane stays");
        let id = (0..nif.blocks.len()).find(|&id| name_of(&nif, id) == SCREEN_SHAPE).unwrap();
        let corners = [[-290.0, 20.0, 47.0], [-290.0, 47.0, 47.0], [-290.0, 47.0, 65.0], [-290.0, 20.0, 65.0]];
        for (point, corner) in root_points(&nif, id).iter().zip(corners) {
            assert!((0..3).all(|k| (point[k] - corner[k]).abs() < 0.01), "the screen is the glass itself: {point:?}");
        }

        let (pose, [x, y, z, _]) = furniture_marker("fo3\\Dungeons\\Vault\\Accessories\\VOverseerTerminal01.NIF");
        assert_eq!(pose, TerminalPose::Desk);
        assert!((x + 233.72).abs() < 0.1 && (y - 34.05).abs() < 0.1 && (z - 8.32).abs() < 0.1, "{x} {y} {z}");
    }
}
