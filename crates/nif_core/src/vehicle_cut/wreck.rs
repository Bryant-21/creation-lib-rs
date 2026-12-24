//! The destroyed vehicle's model ([`Wreck`]), a static whose model and collision hang under one node, [`WRECK_TURN`]:
//! the plugin keyframes whatever collision hangs on the root (`Chassis`).

use super::*;
use crate::operations::collision::{generate_collision_from_geometry, simplify_convex_fit_vertices};

pub const WRECK_TURN: &str = "B21Veh_WreckTurn";
/// BSX Complex: the collision hangs below the root, as on vanilla's hulks.
const BSX_COMPLEX: u64 = 8;
/// Havok | Complex | ExternalEmit, as vanilla's static `Bus_Broken01`.
const MADE_BSX: u64 = 522;
const VF_VERTEX_COLORS: u64 = 0x20;
const SLSF2_VERTEX_COLORS: u64 = 1 << 5;
const HULL_POINTS: usize = 64;
const MIN_HULL_FACE: f64 = 1.0;
/// What the drivable model has that a static wreck must not: its keyframed chassis body and animations.
const LIVE: [&str; 2] = ["bhkNPCollisionObject", "NiControllerManager"];
/// A tyre's tread lower than this share of its radius under the hub is squashed to this share of its depth.
const FLAT_FROM: f64 = 0.6;
const FLAT_TO: f64 = 0.3;
const CRUMPLE: f64 = 0.1;
const DENTS: usize = 12;
const IDENTITY: M3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

type M3 = [[f64; 3]; 3];

/// `hulk` is the converted bytes of the wreck's `source`, when it has one.
pub fn wreck(drivable: &[u8], hulk: Option<&[u8]>, spec: &Spec) -> Result<Vec<u8>, String> {
    let plan = spec.wreck.as_ref().ok_or("the spec has no `wreck`")?;
    let model = load(drivable)?;
    let ground = lowest(&model).ok_or("the drivable model has no vertices")?;
    let mut nif = match &plan.source {
        Some(source) => hung(hulk.ok_or_else(|| format!("{source} was not given"))?, spec, plan, ground)?,
        None => made(model, spec, ground)?,
    };
    to_bytes(&mut nif)
}

fn hung(bytes: &[u8], spec: &Spec, plan: &Wreck, ground: f64) -> Result<NifFile, String> {
    let mut nif = load(bytes)?;
    let listed = tree(&nif);
    let mut doomed = Vec::new();
    for &root in &listed.roots {
        mark_removed(&nif, &listed, root, false, &plan.remove, &mut doomed);
    }
    remove(&mut nif, &doomed);
    let raise = match plan.raise {
        Some(raise) => raise,
        None => ground - lowest(&nif).ok_or("the hulk has no vertices")?,
    };
    let [dx, dy] = plan.shift.unwrap_or(spec.shift);
    hang(&mut nif, plan.yaw.unwrap_or(spec.yaw), [dx, dy, raise])?;
    Ok(nif)
}

/// Moves the root's children and collision under a new [`WRECK_TURN`] node, turned `yaw` degrees about +Z and moved to `at`.
/// The root's own transform is cleared: the game puts the reference's placement there.
fn hang(nif: &mut NifFile, yaw: f64, at: [f64; 3]) -> Result<usize, String> {
    let root = *tree(nif).roots.first().ok_or("no root")?;
    let [sin, cos] = yaw_sin_cos(yaw);
    let turn = [[cos, -sin, 0.0], [sin, cos, 0.0], [0.0, 0.0, 1.0]].map(|row| row.map(|v| v as f32));
    let fields = IndexMap::from([
        ("Name".to_string(), NifValue::String(WRECK_TURN.to_string())),
        ("Translation".to_string(), xyz(at)),
        ("Rotation".to_string(), NifValue::Matrix33(turn)),
    ]);
    let node = nif.add_block("NiNode", Some(fields));
    let held = children(&nif.blocks[root]);
    set_children(&mut nif.blocks[node], held);
    set_children(&mut nif.blocks[root], vec![node as i32]);
    nif.blocks[root].set_field("Translation", xyz([0.0; 3]));
    nif.blocks[root].set_field("Rotation", NifValue::Matrix33(IDENTITY.map(|row| row.map(|v| v as f32))));
    nif.blocks[root].set_field("Scale", NifValue::Float(1.0));
    if let Some(collision) = nif.blocks[root].get_field("Collision Object").map(NifValue::as_i64).filter(|&id| id >= 0) {
        nif.blocks[root].set_field("Collision Object", NifValue::Ref(-1));
        nif.blocks[node].set_field("Collision Object", NifValue::Ref(collision as i32));
        nif.blocks[collision as usize].set_field("Target", NifValue::Ref(node as i32));
    }
    let bsx = *name_ids(nif).get("BSX").ok_or("no BSX block")?;
    let flags = bits(nif.blocks[bsx].get_field("Integer Data")).unwrap_or(0);
    nif.blocks[bsx].set_field("Integer Data", NifValue::UInt(flags | BSX_COMPLEX));
    Ok(node)
}

fn lowest(nif: &NifFile) -> Option<f64> {
    let mut baked = nif.clone();
    bake(&mut baked);
    shapes(&baked).into_iter().flat_map(|id| baked.blocks[id].vertex_data().iter().filter_map(position).map(|p| p[2]).collect::<Vec<_>>()).reduce(f64::min)
}

fn bake(nif: &mut NifFile) {
    crate::processors::apply_transforms(nif, &json!({"apply_animated": true, "apply_collision": true, "apply_controller_manager": true}));
}

fn shapes(nif: &NifFile) -> Vec<usize> {
    tree(nif).order.into_iter().filter(|&id| nif.blocks[id].type_name.ends_with("TriShape")).collect()
}

/// The drivable model wrecked: glass gone, a wheel off (a two-wheeler laid on its side), the others bent, rotor blades snapped,
/// the nose crushed, the body dented and charred, all settled on the ground (a boat lists and sits lower). One static
/// collision round its hull takes it all.
fn made(mut nif: NifFile, spec: &Spec, ground: f64) -> Result<NifFile, String> {
    let mut dice = Dice::new(&spec.output);
    let listed = tree(&nif);
    let mut live = Vec::new();
    for &root in &listed.roots {
        mark_removed(&nif, &listed, root, false, &LIVE.map(String::from), &mut live);
    }
    remove(&mut nif, &live);
    let owner = owners(&nif, spec);
    bake(&mut nif);

    let shown: Vec<(usize, Option<&str>)> = shapes(&nif).into_iter().map(|id| (id, owner.get(&id).map(String::as_str))).collect();
    let mut wheels: Vec<&str> = spec.wheels.keys().map(String::as_str).filter(|w| shown.iter().any(|(_, o)| *o == Some(*w))).collect();
    let gone = (wheels.len() >= 3).then(|| wheels.remove(dice.below(wheels.len())));
    let mut kept: Vec<(usize, Option<&str>)> = shown
        .into_iter()
        .filter(|&(id, part)| !matches!(part, Some(LENS | BRAKE_LENS)) && (gone.is_none() || part != gone) && !glass(&nif, &nif.blocks[id]))
        .collect();
    for rotor in spec.boxes.keys().filter(|name| blades(name)) {
        let held: Vec<usize> = kept.iter().filter(|(_, part)| *part == Some(rotor.as_str())).map(|&(id, _)| id).collect();
        snap(&mut nif, &held, dice.next_u64());
    }
    kept.retain(|&(id, _)| !triangles(&nif.blocks[id]).is_empty());

    let mut data: Vec<Vec<NifValue>> = kept.iter().map(|&(id, _)| nif.blocks[id].vertex_data().into_owned()).collect();
    let body: Vec<([f64; 3], [f64; 3])> = kept
        .iter()
        .zip(&data)
        .filter(|((_, part), _)| part.is_none_or(|p| !wheels.contains(&p)))
        .flat_map(|(_, vs)| vs.iter().filter_map(|v| Some((position(v)?, normal(v).unwrap_or_default()))))
        .collect();
    let damage = damage(&body, &mut dice).ok_or("the drivable model has no body")?;
    for ((_, part), vertices) in kept.iter().zip(&mut data) {
        if let Some(wheel) = part.filter(|p| wheels.contains(p)) {
            bend(vertices, spec, wheel, &mut dice)?;
        }
        vertices.iter_mut().for_each(|v| deform(v, &damage));
    }
    if !spec.wheels.is_empty() && spec.wheels.values().all(|c| c[0].abs() < 10.0) {
        let side = Rigid { m: rotation([0.0, 1.0, 0.0], dice.sign() * dice.range(70.0, 80.0)), origin: [0.0; 3], lift: [0.0; 3] };
        data.iter_mut().flatten().for_each(|v| side.apply(v));
    }
    let all: Vec<[f64; 3]> = data.iter().flatten().filter_map(position).collect();
    let afloat = spec.wheels.is_empty() && !spec.wreck.as_ref().is_some_and(|plan| plan.on_land);
    let rest = if afloat { listing(&all, &mut dice) } else { resting(&all, ground) };
    data.iter_mut().flatten().for_each(|v| rest.apply(v));
    let rested: Vec<[f32; 3]> = data.iter().flatten().filter_map(position).map(|p| p.map(|c| c as f32)).collect();
    let seed = dice.next_u64();
    for ((id, _), mut vertices) in kept.iter().zip(data) {
        vertices.iter_mut().for_each(|v| charred(v, seed));
        let block = &mut nif.blocks[*id];
        block.set_field("Vertex Data", NifValue::Array(vertices));
        let desc = bits(block.get_field("Vertex Desc")).unwrap_or(0);
        block.set_field("Vertex Desc", NifValue::UInt(crate::processors::insert_vertex_attribute(desc, VF_VERTEX_COLORS, 24, &[28, 32, 36])));
        crate::skin::first_person::refresh_data_size(block);
        if let Some(shader) = block.get_field("Shader Property").map(NifValue::as_i64).filter(|&s| s >= 0) {
            let shader = &mut nif.blocks[shader as usize];
            let flags = bits(shader.get_field("Shader Flags 2")).unwrap_or(0);
            shader.set_field("Shader Flags 2", NifValue::UInt(flags | SLSF2_VERTEX_COLORS));
        }
    }

    let root = *tree(&nif).roots.first().ok_or("no root")?;
    set_children(&mut nif.blocks[root], kept.iter().map(|&(id, _)| id as i32).collect());
    let reachable = crate::skin::first_person::reachable_from_root(&nif);
    let unreachable: Vec<usize> = (0..nif.blocks.len()).filter(|id| !reachable.contains(id)).collect();
    nif.remove_blocks(&unreachable);
    nif.rebuild_header();
    let node = hang(&mut nif, 0.0, [0.0; 3])?;
    let bsx = *name_ids(&nif).get("BSX").ok_or("no BSX block")?;
    nif.blocks[bsx].set_field("Integer Data", NifValue::UInt(MADE_BSX));
    // A mesh of its convex hull: a convex collision on STATIC can crash the workshop's placement sweep, and the hull's few
    // faces compress at once.
    let fit = simplify_convex_fit_vertices(&rested, HULL_POINTS);
    let hull = havok_native::geometry::preview::convex_hull_simplices(&fit.iter().map(|p| p.map(f64::from)).collect::<Vec<_>>())?;
    // The hull's slivers (collinear points on its flat sides) are left out: the compressed mesh refuses them.
    let corner = |i: usize| fit[i].map(f64::from);
    let faces: Vec<[i32; 3]> = hull
        .iter()
        .filter(|t| {
            let [a, b, c] = t.map(corner);
            dist(cross([0, 1, 2].map(|k| b[k] - a[k]), [0, 1, 2].map(|k| c[k] - a[k])), [0.0; 3]) > 2.0 * MIN_HULL_FACE
        })
        .map(|t| t.map(|i| i as i32))
        .collect();
    let params = CollisionParams {
        shape_type: ShapeType::AutoCompressedMesh,
        layer: "STATIC",
        profile: mk_core::game_profiles::detect_game(i64::from(nif.header.bs_version)),
        ..CollisionParams::default()
    };
    let fitted = generate_collision_from_geometry(&mut nif, node, &fit, Some(&faces), &params);
    if !fitted.success {
        return Err(format!("collision: {}", fitted.description));
    }
    let _ = crate::operations::mesh::update_bounds(&mut nif, None);
    Ok(nif)
}

fn owners(nif: &NifFile, spec: &Spec) -> HashMap<usize, String> {
    fn walk(nif: &NifFile, listed: &Tree, id: usize, part: Option<&str>, parts: &HashSet<&str>, out: &mut HashMap<usize, String>) {
        let own = name(&nif.blocks[id]);
        let part = if parts.contains(own) { Some(own) } else { part };
        if nif.blocks[id].type_name.ends_with("TriShape") {
            if let Some(part) = part {
                out.insert(id, part.to_string());
            }
            return;
        }
        for &child in &listed.children[id] {
            walk(nif, listed, child, part, parts, out);
        }
    }
    let rotors = spec.boxes.keys().map(String::as_str).filter(|name| blades(name));
    let parts: HashSet<&str> = spec.wheels.keys().map(String::as_str).chain([LENS, BRAKE_LENS]).chain(rotors).collect();
    let listed = tree(nif);
    let mut out = HashMap::new();
    for &root in &listed.roots {
        walk(nif, &listed, root, None, &parts, &mut out);
    }
    out
}

/// Glass: an effect shader's shape, or a see-through one whose material is a window's or glass.
fn glass(nif: &NifFile, shape: &NifBlock) -> bool {
    let block = |field: &str| shape.get_field(field).map(NifValue::as_i64).filter(|&id| id >= 0).and_then(|id| nif.blocks.get(id as usize));
    let Some(shader) = block("Shader Property") else { return false };
    let material = name(shader).to_ascii_lowercase();
    shader.type_name == "BSEffectShaderProperty" || (block("Alpha Property").is_some() && (material.contains("glass") || material.contains("window")))
}

fn blades(part: &str) -> bool {
    part.starts_with("Rotor") || part.starts_with("Prop") || part.ends_with("Propeller")
}

/// Each quarter round the rotor's axis (its thinnest extent, through its middle) is cut off at 25 to 65 percent of its reach.
/// The quarters are split first, so a blade drawn hub to tip in one face, or tip to tip, is cut too.
fn snap(nif: &mut NifFile, shapes: &[usize], seed: u64) {
    let points: Vec<[f64; 3]> = shapes.iter().flat_map(|&id| nif.blocks[id].vertex_data().iter().filter_map(position).collect::<Vec<_>>()).collect();
    let Some((lo, hi)) = bounds(&points) else { return };
    let axis = (0..3).min_by(|&a, &b| (hi[a] - lo[a]).total_cmp(&(hi[b] - lo[b]))).unwrap_or(2);
    let [u, v] = [(axis + 1) % 3, (axis + 2) % 3];
    let middle = [0, 1, 2].map(|k| (lo[k] + hi[k]) / 2.0);
    let radius = |p: [f64; 3]| (p[u] - middle[u]).hypot(p[v] - middle[v]);
    let reach = points.iter().map(|&p| radius(p)).fold(0.0, f64::max);
    for &id in shapes {
        let block = &mut nif.blocks[id];
        let mut vertices = block.vertex_data().into_owned();
        let faces = triangles(block);
        let size = vertex_bytes(block, vertices.len(), faces.len());
        let mut kept = Vec::new();
        for (quarter, [su, sv]) in [[1.0, 1.0], [1.0, -1.0], [-1.0, 1.0], [-1.0, -1.0]].into_iter().enumerate() {
            let half = clip(&mut vertices, &faces, |p| su * (middle[u] - p[u]));
            let piece = clip(&mut vertices, &half, |p| sv * (middle[v] - p[v]));
            let length = reach * (0.25 + 0.4 * fraction(splitmix(seed ^ quarter as u64)));
            kept.extend(clip(&mut vertices, &piece, |p| radius(p) - length));
        }
        let (used, faces) = compact(&kept);
        set_geometry(block, used.iter().map(|&i| vertices[i].clone()).collect(), &faces, size);
    }
}

/// The wheel's tyre squashed flat at the bottom, then the wheel bent about its hub: cambered 8 to 18 degrees and
/// toed up to 8.
fn bend(vertices: &mut [NifValue], spec: &Spec, wheel: &str, dice: &mut Dice) -> Result<(), String> {
    let hub = spec.wheels[wheel];
    let radius = match spec.wheel_sizes.get(wheel) {
        Some(&[radius, _]) => radius,
        None => spec.wheel_radius.ok_or("wheels need `wheel_radius`")?,
    };
    let floor = hub[2] - FLAT_FROM * radius;
    let squash = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, FLAT_TO]];
    let camber = rotation([0.0, 1.0, 0.0], dice.sign() * dice.range(8.0, 18.0));
    let bent = Rigid { m: matmul(rotation([0.0, 0.0, 1.0], dice.sign() * dice.range(0.0, 8.0)), camber), origin: hub, lift: [0.0; 3] };
    for vertex in vertices {
        if let Some(p) = position(vertex).filter(|p| p[2] < floor) {
            warp(vertex, [p[0], p[1], floor + FLAT_TO * (p[2] - floor)], squash);
        }
        bent.apply(vertex);
    }
    Ok(())
}

/// A dent: the surface within `radius` of `centre` pushed `depth` along `inward`, smoothly to nothing at the rim.
struct Dent {
    centre: [f64; 3],
    inward: [f64; 3],
    radius: f64,
    depth: f64,
}

/// The body's damage: its nose, the front [`CRUMPLE`] of its length, is crushed back and down, and [`DENTS`] dents, each on an
/// outward-facing vertex, are pushed in along its normal, 4 to 10 percent of the body's diagonal across and 15 to 35 percent
/// of that deep, but at most 8 percent of its thinnest extent.
struct Damage {
    front: f64,
    zone: f64,
    dents: Vec<Dent>,
}

fn damage(body: &[([f64; 3], [f64; 3])], dice: &mut Dice) -> Option<Damage> {
    let points: Vec<[f64; 3]> = body.iter().map(|&(p, _)| p).collect();
    let (lo, hi) = bounds(&points)?;
    let size = [0, 1, 2].map(|k| hi[k] - lo[k]);
    let thin = size.iter().copied().fold(f64::INFINITY, f64::min);
    let middle = [0, 1, 2].map(|k| (lo[k] + hi[k]) / 2.0);
    let outer: Vec<([f64; 3], [f64; 3])> = body.iter().copied().filter(|(p, n)| (0..3).map(|k| n[k] * (p[k] - middle[k])).sum::<f64>() > 0.0).collect();
    let mut dents = Vec::new();
    for _ in 0..if outer.is_empty() { 0 } else { DENTS } {
        let (centre, normal) = outer[dice.below(outer.len())];
        let radius = dice.range(0.04, 0.1) * dist(lo, hi);
        dents.push(Dent { centre, inward: normal.map(|c| -c), radius, depth: (dice.range(0.15, 0.35) * radius).min(0.08 * thin) });
    }
    Some(Damage { front: hi[1] - CRUMPLE * size[1], zone: CRUMPLE * size[1], dents })
}

fn deform(vertex: &mut NifValue, damage: &Damage) {
    let Some(mut p) = position(vertex) else { return };
    let mut jacobian = IDENTITY;
    let t = ((p[1] - damage.front) / damage.zone).clamp(0.0, 1.0);
    if t > 0.0 {
        p = [p[0], p[1] - 0.45 * damage.zone * t.powf(1.5), p[2] - 0.15 * damage.zone * t * t];
        jacobian = [[1.0, 0.0, 0.0], [0.0, 1.0 - 0.675 * t.sqrt(), 0.0], [0.0, -0.3 * t, 1.0]];
    }
    for d in &damage.dents {
        let offset = [0, 1, 2].map(|k| p[k] - d.centre[k]);
        let reach = dist(offset, [0.0; 3]) / d.radius;
        if reach >= 1.0 {
            continue;
        }
        let s = 1.0 - reach * reach;
        // f = s^2 along `inward`; its gradient is -4 s (p - c) / r^2.
        let gradient = offset.map(|c| -4.0 * s * c / (d.radius * d.radius));
        let step = [0, 1, 2].map(|r| [0, 1, 2].map(|c| f64::from(u8::from(r == c)) + d.depth * d.inward[r] * gradient[c]));
        p = [0, 1, 2].map(|k| p[k] + d.depth * s * s * d.inward[k]);
        jacobian = matmul(step, jacobian);
    }
    warp(vertex, p, jacobian);
}

struct Rigid {
    m: M3,
    origin: [f64; 3],
    lift: [f64; 3],
}

impl Rigid {
    fn apply(&self, vertex: &mut NifValue) {
        *vertex = rotated(vertex, self.m, self.origin);
        if let (Some(p), NifValue::Struct(fields)) = (position(vertex), &mut *vertex) {
            fields.insert("Vertex".to_string(), xyz([0, 1, 2].map(|k| p[k] + self.lift[k])));
        }
    }
}

/// Rests on the facet of the lower hull under its middle (the lowest point in each of 10 x 10 columns, the plane under all
/// of them highest there), turned level and lowered until its lowest point touches `ground`.
fn resting(points: &[[f64; 3]], ground: f64) -> Rigid {
    const COLUMNS: usize = 10;
    let Some((lo, hi)) = bounds(points) else { return Rigid { m: IDENTITY, origin: [0.0; 3], lift: [0.0; 3] } };
    let mut columns: Vec<Option<[f64; 3]>> = vec![None; COLUMNS * COLUMNS];
    let column = |p: [f64; 3], k: usize| (((p[k] - lo[k]) / (hi[k] - lo[k]).max(1e-6) * COLUMNS as f64) as usize).min(COLUMNS - 1);
    for &p in points {
        let slot = &mut columns[column(p, 0) * COLUMNS + column(p, 1)];
        if slot.is_none_or(|q| p[2] < q[2]) {
            *slot = Some(p);
        }
    }
    let low: Vec<[f64; 3]> = columns.into_iter().flatten().collect();
    let middle = [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0];
    let mut best: Option<(f64, [f64; 3])> = None;
    for i in 0..low.len() {
        for j in i + 1..low.len() {
            for k in j + 1..low.len() {
                let Some(plane) = plane([low[i], low[j], low[k]]) else { continue };
                let height = |x: f64, y: f64| plane[0] + plane[1] * x + plane[2] * y;
                if !under([low[i], low[j], low[k]], middle) || best.is_some_and(|(top, _)| height(middle[0], middle[1]) <= top) {
                    continue;
                }
                if low.iter().all(|q| q[2] >= height(q[0], q[1]) - 0.01) {
                    best = Some((height(middle[0], middle[1]), plane));
                }
            }
        }
    }
    let [a, b, c] = best.map_or([lo[2], 0.0, 0.0], |(_, plane)| plane);
    let up = [-b, -c, 1.0];
    let axis = cross(up, [0.0, 0.0, 1.0]);
    let angle = dist(axis, [0.0; 3]).atan2(up[2]).to_degrees();
    let m = if angle.abs() < 1e-6 { IDENTITY } else { rotation(axis, angle) };
    let origin = [middle[0], middle[1], a + b * middle[0] + c * middle[1]];
    let turned = points.iter().map(|&p| mul(m, [0, 1, 2].map(|k| p[k] - origin[k]))[2] + origin[2]).fold(f64::INFINITY, f64::min);
    Rigid { m, origin, lift: [0.0, 0.0, ground - turned] }
}

/// A vehicle without wheels (a boat) lists 5 to 10 degrees to a side and 2 to 4 to an end about its middle at the origin's
/// height (the waterline), and sits a tenth of its height lower.
fn listing(points: &[[f64; 3]], dice: &mut Dice) -> Rigid {
    let Some((lo, hi)) = bounds(points) else { return Rigid { m: IDENTITY, origin: [0.0; 3], lift: [0.0; 3] } };
    let roll = rotation([0.0, 1.0, 0.0], dice.sign() * dice.range(5.0, 10.0));
    let pitch = rotation([1.0, 0.0, 0.0], dice.sign() * dice.range(2.0, 4.0));
    Rigid { m: matmul(pitch, roll), origin: [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0, 0.0], lift: [0.0, 0.0, -0.1 * (hi[2] - lo[2])] }
}

/// The plane `z = a + b x + c y` through three points; none when they stand in a vertical plane.
fn plane(p: [[f64; 3]; 3]) -> Option<[f64; 3]> {
    let (u, v) = ([0, 1, 2].map(|k| p[1][k] - p[0][k]), [0, 1, 2].map(|k| p[2][k] - p[0][k]));
    let n = cross(u, v);
    if n[2].abs() < 1e-6 {
        return None;
    }
    let (b, c) = (-n[0] / n[2], -n[1] / n[2]);
    Some([p[0][2] - b * p[0][0] - c * p[0][1], b, c])
}

fn under(p: [[f64; 3]; 3], xy: [f64; 2]) -> bool {
    let edge = |a: [f64; 3], b: [f64; 3]| (b[0] - a[0]) * (xy[1] - a[1]) - (b[1] - a[1]) * (xy[0] - a[0]);
    let sides = [edge(p[0], p[1]), edge(p[1], p[2]), edge(p[2], p[0])];
    sides.iter().all(|&s| s >= 0.0) || sides.iter().all(|&s| s <= 0.0)
}

/// The vertex colour that chars the shape's texture (FO4 multiplies the diffuse by it): 1 - 0.8 (0.55 + 0.45 noise) warmed
/// (1, 0.94, 0.88), so 20 to 56 percent of the texture shows, with rust in patches about a metre across. A colour the vertex
/// had is kept under it.
fn charred(vertex: &mut NifValue, seed: u64) {
    let Some(p) = position(vertex) else { return };
    let shade = 1.0 - 0.8 * (0.55 + 0.45 * noise(p, 90.0, seed ^ 0x51ED_27A3));
    let n = 0.7 * noise(p, 60.0, seed) + 0.3 * noise(p, 12.0, seed ^ 0x9E37_79B9);
    let t = smoothstep(0.45, 0.72, n);
    let (soot, rust) = ([shade, 0.94 * shade, 0.88 * shade], [0.42, 0.24, 0.12]);
    let NifValue::Struct(fields) = vertex else { return };
    let had = match fields.get("Vertex Colors") {
        Some(NifValue::Struct(c)) => ["r", "g", "b", "a"].map(|k| value_f64(c.get(k)).map_or(1.0, |v| v / 255.0)),
        _ => [1.0; 4],
    };
    let colour = [0, 1, 2].map(|k| (soot[k] + t * (rust[k] - soot[k])) * had[k]).into_iter().chain([had[3]]);
    let byte = |v: f64| NifValue::UInt((v.clamp(0.0, 1.0) * 255.0).round() as u64);
    fields.insert("Vertex Colors".to_string(), NifValue::Struct(["r", "g", "b", "a"].iter().zip(colour).map(|(k, v)| (k.to_string(), byte(v))).collect()));
}

fn normal(vertex: &NifValue) -> Option<[f64; 3]> {
    let NifValue::Struct(fields) = vertex else { return None };
    vec3(fields.get("Normal"))
}

fn bits(value: Option<&NifValue>) -> Option<u64> {
    value.map(|v| v.as_i64() as u64)
}

fn smoothstep(from: f64, to: f64, x: f64) -> f64 {
    let t = ((x - from) / (to - from)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn noise(p: [f64; 3], scale: f64, seed: u64) -> f64 {
    let q = p.map(|c| c / scale);
    let cell = q.map(|c| c.floor());
    let f = [0, 1, 2].map(|k| smoothstep(0.0, 1.0, q[k] - cell[k]));
    let corner = |dx: i64, dy: i64, dz: i64| {
        let [x, y, z] = [cell[0] as i64 + dx, cell[1] as i64 + dy, cell[2] as i64 + dz];
        fraction(splitmix(seed ^ (x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (y as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F) ^ (z as u64).wrapping_mul(0x1656_67B1_9E37_79F9)))
    };
    let lerp = |a: f64, b: f64, t: f64| a + (b - a) * t;
    let plane = |dz: i64| lerp(lerp(corner(0, 0, dz), corner(1, 0, dz), f[0]), lerp(corner(0, 1, dz), corner(1, 1, dz), f[0]), f[1]);
    lerp(plane(0), plane(1), f[2])
}

/// The wreck's choices, seeded by FNV-1a of the vehicle's name so every run agrees.
struct Dice(u64);

impl Dice {
    fn new(name: &str) -> Self {
        Self(name.bytes().fold(0xCBF2_9CE4_8422_2325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01B3)))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        splitmix(self.0)
    }

    fn range(&mut self, from: f64, to: f64) -> f64 {
        from + fraction(self.next_u64()) * (to - from)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    fn sign(&mut self) -> f64 {
        if self.next_u64() & 1 == 0 { 1.0 } else { -1.0 }
    }
}

fn splitmix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn fraction(bits: u64) -> f64 {
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

fn bounds(points: &[[f64; 3]]) -> Option<([f64; 3], [f64; 3])> {
    let first = *points.first()?;
    Some(points.iter().fold((first, first), |(lo, hi), p| ([0, 1, 2].map(|k| lo[k].min(p[k])), [0, 1, 2].map(|k| hi[k].max(p[k])))))
}

fn mul(m: M3, v: [f64; 3]) -> [f64; 3] {
    m.map(|row| row[0] * v[0] + row[1] * v[1] + row[2] * v[2])
}

fn matmul(a: M3, b: M3) -> M3 {
    [0, 1, 2].map(|r| [0, 1, 2].map(|c| (0..3).map(|k| a[r][k] * b[k][c]).sum()))
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

/// `vertex` moved to `to` by a deformation with Jacobian `j` there: the normal goes by j's cofactor matrix (det j times its
/// inverse transpose), the tangent and bitangent by j.
fn warp(vertex: &mut NifValue, to: [f64; 3], j: M3) {
    let NifValue::Struct(fields) = vertex else { return };
    let cofactor = [0, 1, 2].map(|r| [0, 1, 2].map(|c| {
        let (r1, r2, c1, c2) = ((r + 1) % 3, (r + 2) % 3, (c + 1) % 3, (c + 2) % 3);
        j[r1][c1] * j[r2][c2] - j[r1][c2] * j[r2][c1]
    }));
    let unit = |v: [f64; 3]| {
        let length = dist(v, [0.0; 3]);
        if length > 1e-9 { v.map(|c| c / length) } else { v }
    };
    fields.insert("Vertex".to_string(), xyz(to));
    if let Some(n) = vec3(fields.get("Normal")) {
        fields.insert("Normal".to_string(), xyz(unit(mul(cofactor, n))));
    }
    if let Some(t) = vec3(fields.get("Tangent")) {
        fields.insert("Tangent".to_string(), xyz(unit(mul(j, t))));
    }
    if let Some(b) = bitangent(fields) {
        for (key, value) in BITANGENT.iter().zip(unit(mul(j, b))) {
            fields.insert(key.to_string(), NifValue::Float(value));
        }
    }
}
