//! An aircraft's control surfaces (flaps, ailerons, elevators, rudders) cut out of its drawn shapes onto hinge nodes,
//! and the doors that close its wheel wells while the gear is up.

use super::*;

/// Distance (game units) within which a point lies on a cutting plane.
const ON: f64 = 1e-3;

/// A flap or a rudder: `hinge` is its hinge line's two ends (after the turn and raise, as `boxes` is); its node sits at their middle.
/// Whole mesh pieces inside one of the `boxes` go with it (pieces meeting only at an edge three or more triangles share count as apart).
/// `cut`: the model has no such piece, so everything behind the hinge and inside the boxes is sliced off at the hinge and the
/// boxes' ends, and both sides are closed.
/// `turn` turns a surface modelled moved back to rest, in degrees right-handed about the hinge from its first end to its second.
/// `of`: an earlier surface to cut from too.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Surface {
    pub hinge: [[f64; 3]; 2],
    pub boxes: Vec<[f64; 6]>,
    #[serde(default)]
    pub cut: bool,
    #[serde(default)]
    pub shapes: Vec<String>,
    #[serde(default)]
    pub turn: f64,
    #[serde(default)]
    pub of: Option<String>,
}

/// A wheel well's door, closed: `patches` are grids of points (rows from one rim of the hole in `shape` to the other). It
/// wears what `shape` shows on its underside `skin` (x, y) away and hangs under a hidden node, which the plugin shows while
/// the gear is up.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cover {
    pub shape: String,
    pub skin: [f64; 2],
    pub patches: Vec<Vec<Vec<[f64; 3]>>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Surfaces {
    #[serde(default)]
    pub surfaces: IndexMap<String, Surface>,
    #[serde(default)]
    pub covers: IndexMap<String, Cover>,
}

pub fn add_surfaces(bytes: &[u8], spec: &Surfaces) -> Result<Cut, String> {
    let mut nif = load(bytes)?;
    let parts = apply(&mut nif, &spec.surfaces, &spec.covers)?;
    Ok(Cut { bytes: to_bytes(&mut nif)?, parts })
}

pub(super) fn apply(nif: &mut NifFile, surfaces: &IndexMap<String, Surface>, covers: &IndexMap<String, Cover>) -> Result<Vec<(String, usize)>, String> {
    let mut report = Vec::new();
    for (part, surface) in surfaces {
        if name_ids(nif).contains_key(part) {
            return Err(format!("{part}: the model already has it"));
        }
        let [a, b] = surface.hinge;
        let pivot = [0, 1, 2].map(|k| ((a[k] + b[k]) / 2.0 * 4.0).round() / 4.0);
        let of = match &surface.of {
            Some(from) => Some(*name_ids(nif).get(from).ok_or_else(|| format!("{part}: no surface {from}"))?),
            None => None,
        };
        let node = add_node(nif, part, pivot, (0, [0.0; 3])).0;
        let mut count = 0;
        let shapes: Vec<usize> = tree(nif)
            .order
            .into_iter()
            .filter(|&id| nif.blocks[id].type_name.ends_with("TriShape"))
            .filter(|&id| surface.shapes.is_empty() || surface.shapes.iter().any(|s| s == name(&nif.blocks[id])))
            .collect();
        for id in shapes {
            let block = &nif.blocks[id];
            // What is already under a moving part's node is in that node's frame, not the model's.
            let held = of.filter(|&from| children(&nif.blocks[from]).contains(&(id as i32)));
            if held.is_none() && moving(nif, id) {
                continue;
            }
            let frame = held.and_then(|from| vec3(nif.blocks[from].get_field("Translation"))).unwrap_or([0.0; 3]);
            let shifted = |vertex: &NifValue, sign: f64| {
                let p = position(vertex).unwrap_or_default();
                moved(vertex, [0, 1, 2].map(|k| p[k] + sign * frame[k]), None)
            };
            let mut vertices: Vec<NifValue> = block.vertex_data().iter().map(|vertex| shifted(vertex, 1.0)).collect();
            let faces = triangles(block);
            let size = vertex_bytes(block, vertices.len(), faces.len());
            let points = positions(&vertices, name(block))?;
            let old = vertices.len();
            let (taken, left) = if surface.cut { sliced(&mut vertices, &faces, surface) } else { whole(&points, &faces, surface) };
            if taken.is_empty() {
                continue;
            }
            // Both sides of a cut are stored as half floats: rounded alike, its edges still meet.
            for vertex in &mut vertices[old..] {
                if let Some(p) = position(vertex) {
                    *vertex = moved(vertex, p.map(as_half), None);
                }
            }
            let turn = (surface.turn != 0.0).then(|| rotation([0, 1, 2].map(|k| b[k] - a[k]), surface.turn));
            let (used, own) = compact(&taken);
            let data: Vec<NifValue> = used
                .iter()
                .map(|&i| moved(&vertices[i], { let p = position(&vertices[i]).unwrap_or_default(); [0, 1, 2].map(|k| p[k] - pivot[k]) }, None))
                .map(|vertex| match turn {
                    Some(m) => rotated(&vertex, m, [0.0; 3]),
                    None => vertex,
                })
                .collect();
            let from = nif.clone();
            let clone = copy_blocks(&from, &[id], nif, Some(node))[&id];
            fill(&mut nif.blocks[clone], &format!("{part}:{}", report.len() + count), data, &own, size);
            let (used, own) = compact(&left);
            set_geometry(&mut nif.blocks[id], used.iter().map(|&i| shifted(&vertices[i], -1.0)).collect(), &own, size);
            count += taken.len();
        }
        if count == 0 {
            return Err(format!("nothing to cut for {part}"));
        }
        report.push((part.clone(), count));
    }
    for (part, cover) in covers {
        report.push((part.clone(), add_cover(nif, part, cover)?));
    }
    Ok(report)
}

fn moving(nif: &NifFile, id: usize) -> bool {
    let mut at = id;
    while let Some(up) = nif.blocks.iter().position(|b| children(b).contains(&(at as i32))) {
        if up != 0 && vec3(nif.blocks[up].get_field("Translation")).is_some_and(|t| t.iter().any(|c| c.abs() > ON)) {
            return true;
        }
        at = up;
    }
    false
}

fn as_half(v: f64) -> f64 {
    if v.abs() < 1e-3 {
        return 0.0;
    }
    let step = (v.abs().log2().floor() - 10.0).exp2();
    (v / step).round() * step
}

fn fill(block: &mut NifBlock, name: &str, data: Vec<NifValue>, faces: &[[usize; 3]], size: usize) {
    let reach = data.iter().filter_map(position).map(|p| dist(p, [0.0; 3])).fold(0.0, f64::max);
    block.set_field("Name", NifValue::String(name.to_string()));
    set_geometry(block, data, faces, size);
    block.set_field(
        "Bounding Sphere",
        NifValue::Struct(IndexMap::from([("Center".to_string(), xyz([0.0; 3])), ("Radius".to_string(), NifValue::Float(reach))])),
    );
}

type Faces = Vec<[usize; 3]>;

/// Welded vertex ids, at 2 decimals.
fn weld(points: &[[f64; 3]]) -> Vec<usize> {
    let mut seen: HashMap<[i64; 3], usize> = HashMap::new();
    points
        .iter()
        .map(|p| {
            let next = seen.len();
            *seen.entry(p.map(|c| (c * 100.0).round() as i64)).or_insert(next)
        })
        .collect()
}

fn whole(points: &[[f64; 3]], faces: &Faces, surface: &Surface) -> (Faces, Faces) {
    let ids = weld(points);
    let mut edges: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
    for (f, face) in faces.iter().enumerate() {
        for k in 0..3 {
            let (a, b) = (ids[face[k]], ids[face[(k + 1) % 3]]);
            edges.entry((a.min(b), a.max(b))).or_default().push(f);
        }
    }
    let mut joined: Vec<Vec<usize>> = vec![Vec::new(); faces.len()];
    for pair in edges.values().filter(|shared| shared.len() == 2) {
        joined[pair[0]].push(pair[1]);
        joined[pair[1]].push(pair[0]);
    }
    let (mut seen, mut taken) = (vec![false; faces.len()], vec![false; faces.len()]);
    for start in 0..faces.len() {
        if seen[start] {
            continue;
        }
        seen[start] = true;
        let mut piece = vec![start];
        let mut at = 0;
        while at < piece.len() {
            for &next in &joined[piece[at]] {
                if !std::mem::replace(&mut seen[next], true) {
                    piece.push(next);
                }
            }
            at += 1;
        }
        if surface.boxes.iter().any(|b| piece.iter().all(|&f| faces[f].iter().all(|&i| in_boxes(&[*b], points[i])))) {
            piece.iter().for_each(|&f| taken[f] = true);
        }
    }
    let side = |want: bool| faces.iter().zip(&taken).filter(|&(_, &t)| t == want).map(|(f, _)| *f).collect();
    (side(true), side(false))
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn unit(v: [f64; 3]) -> [f64; 3] {
    let length = dot(v, v).sqrt();
    v.map(|c| c / length)
}

/// A cutting plane; the surface is where `side` is negative.
#[derive(Clone, Copy)]
struct Plane {
    normal: [f64; 3],
    at: [f64; 3],
}

impl Plane {
    fn side(&self, p: [f64; 3]) -> f64 {
        let s = dot(self.normal, [0, 1, 2].map(|k| p[k] - self.at[k]));
        if s.abs() < ON { 0.0 } else { s }
    }
}

fn sliced(vertices: &mut Vec<NifValue>, faces: &Faces, surface: &Surface) -> (Faces, Faces) {
    let [a, b] = surface.hinge;
    let along = [0, 1, 2].map(|k| b[k] - a[k]);
    // A wing's hinge runs across (X) and is cut straight down; a fin's runs up and is cut straight across.
    let (run, thick) = if along[0].abs() > along[2].abs() { (0, 2) } else { (2, 0) };
    let axis = |k: usize, sign: f64| [0, 1, 2].map(|j| if j == k { sign } else { 0.0 });
    let mut normal = unit(cross(along, axis(thick, 1.0)));
    if normal[1] < 0.0 {
        normal = normal.map(|c| -c);
    }
    let hinge = Plane { normal, at: a };
    let (mut taken, mut rest) = (Vec::new(), faces.clone());
    for region in &surface.boxes {
        let end = |sign: f64| {
            let mut at = [0.0; 3];
            at[run] = region[2 * run + usize::from(sign > 0.0)];
            Plane { normal: axis(run, sign), at }
        };
        let planes = [end(-1.0), end(1.0), hinge];
        let mut made: HashMap<(usize, usize, usize), usize> = HashMap::new();
        let (mut inside, mut outside): (Faces, Faces) = (Vec::new(), Vec::new());
        for face in &rest {
            let mut polygon = face.to_vec();
            let mut cast_off: Faces = Vec::new();
            for (p, plane) in planes.iter().enumerate() {
                let (mut near, mut far) = (Vec::new(), Vec::new());
                for k in 0..polygon.len() {
                    let (i, j) = (polygon[k], polygon[(k + 1) % polygon.len()]);
                    let [si, sj] = [i, j].map(|v| plane.side(position(&vertices[v]).unwrap_or_default()));
                    if si <= 0.0 {
                        near.push(i);
                    }
                    if si >= 0.0 {
                        far.push(i);
                    }
                    if si * sj < 0.0 {
                        let (lo, hi, slo, shi) = if i < j { (i, j, si, sj) } else { (j, i, sj, si) };
                        let at = *made.entry((p, lo, hi)).or_insert_with(|| {
                            vertices.push(unit_frame(lerp(&vertices[lo], &vertices[hi], slo / (slo - shi))));
                            vertices.len() - 1
                        });
                        near.push(at);
                        far.push(at);
                    }
                }
                let flat = |poly: &[usize]| poly.iter().all(|&v| plane.side(position(&vertices[v]).unwrap_or_default()) == 0.0);
                if near.len() < 3 || flat(&near) {
                    polygon.clear();
                    break;
                }
                if far.len() >= 3 && !flat(&far) {
                    cast_off.extend(fan(&far));
                }
                polygon = near;
            }
            let held = polygon.len() >= 3 && polygon.iter().all(|&v| in_boxes(&[grown(region, run)], position(&vertices[v]).unwrap_or_default()));
            if held {
                inside.extend(fan(&polygon));
                outside.extend(cast_off);
            } else {
                outside.push(*face);
            }
        }
        for plane in &planes {
            let (own, other) = caps(vertices, &inside, plane);
            taken.extend(own);
            outside.extend(other);
        }
        taken.extend(inside);
        rest = outside;
    }
    (taken, rest)
}

/// `region` a touch longer along `run`, whose ends the cut itself has just made.
fn grown(region: &[f64; 6], run: usize) -> [f64; 6] {
    let mut region = *region;
    region[2 * run] -= 2.0 * ON;
    region[2 * run + 1] += 2.0 * ON;
    region
}

fn fan(polygon: &[usize]) -> Faces {
    (2..polygon.len()).map(|k| [polygon[0], polygon[k - 1], polygon[k]]).collect()
}

/// The faces that close the open edges `inside` has on `plane`: its own, and the ones that close the
/// hole it leaves. They wear one texel, from the middle of the widest face (panel lines run along the cuts).
fn caps(vertices: &mut Vec<NifValue>, inside: &Faces, plane: &Plane) -> (Faces, Faces) {
    let points: Vec<[f64; 3]> = vertices.iter().map(|v| position(v).unwrap_or_default()).collect();
    let ids = weld(&points);
    let width = |f: &[usize; 3]| {
        let [p, q, r] = f.map(|i| points[i]);
        let n = cross([0, 1, 2].map(|k| q[k] - p[k]), [0, 1, 2].map(|k| r[k] - p[k]));
        dot(n, n)
    };
    let Some([x, y, z]) = inside.iter().copied().max_by(|f, g| width(f).total_cmp(&width(g))) else { return Default::default() };
    let texel = lerp(&lerp(&vertices[x], &vertices[y], 0.5), &vertices[z], 1.0 / 3.0);
    let mut edges: IndexMap<(usize, usize), (usize, usize)> = IndexMap::new();
    for face in inside {
        for k in 0..3 {
            let (i, j) = (face[k], face[(k + 1) % 3]);
            if plane.side(points[i]) == 0.0 && plane.side(points[j]) == 0.0 && ids[i] != ids[j] && edges.shift_remove(&(ids[j], ids[i])).is_none() {
                edges.insert((ids[i], ids[j]), (i, j));
            }
        }
    }
    let mut chains: Vec<Vec<usize>> = Vec::new();
    while !edges.is_empty() {
        // A chain starts where no edge leads, or anywhere round a closed loop.
        let start = edges.keys().position(|(from, _)| !edges.keys().any(|(_, to)| to == from)).unwrap_or(0);
        let Some((_, (i, j))) = edges.shift_remove_index(start) else { break };
        let mut chain = vec![i, j];
        while let Some(at) = edges.keys().position(|(from, _)| *from == ids[chain[chain.len() - 1]]) {
            let Some((_, (_, next))) = edges.shift_remove_index(at) else { break };
            chain.push(next);
        }
        chains.push(chain);
    }
    let gap = |from: &[usize], to: &[usize]| dist(points[from[from.len() - 1]], points[to[0]]);
    let (mut own, mut other) = (Vec::new(), Vec::new());
    while let Some(mut ring) = chains.pop() {
        // The wing's upper and lower edges are two chains: each ring takes on whichever starts nearest its end.
        while let Some(next) = (0..chains.len()).min_by(|&x, &y| gap(&ring, &chains[x]).total_cmp(&gap(&ring, &chains[y]))) {
            if gap(&ring, &ring) <= gap(&ring, &chains[next]) {
                break;
            }
            ring.extend(chains.swap_remove(next));
        }
        let mut seen = HashSet::new();
        ring.retain(|&v| seen.insert(ids[v]));
        if ring.len() < 3 {
            continue;
        }
        let ears = ears(&ring.iter().map(|&v| points[v]).collect::<Vec<_>>(), plane.normal);
        for (outward, faces) in [(plane.normal, &mut own), (plane.normal.map(|c| -c), &mut other)] {
            let first = vertices.len();
            for &v in &ring {
                let flat = faced(&texel, points[v], outward);
                vertices.push(flat);
            }
            for &[x, y, z] in &ears {
                let [p, q, r] = [x, y, z].map(|k| points[ring[k]]);
                let n = cross([0, 1, 2].map(|k| q[k] - p[k]), [0, 1, 2].map(|k| r[k] - p[k]));
                let face = if dot(n, outward) >= 0.0 { [x, y, z] } else { [x, z, y] };
                faces.push(face.map(|k| k + first));
            }
        }
    }
    (own, other)
}

fn faced(vertex: &NifValue, p: [f64; 3], normal: [f64; 3]) -> NifValue {
    let mut out = moved(vertex, p, None);
    if let NifValue::Struct(fields) = &mut out {
        let tangent = unit(cross(if normal[2].abs() < 0.9 { [0.0, 0.0, 1.0] } else { [1.0, 0.0, 0.0] }, normal));
        fields.insert("Normal".to_string(), xyz(normal));
        if fields.contains_key("Tangent") {
            fields.insert("Tangent".to_string(), xyz(tangent));
        }
        for (key, value) in BITANGENT.iter().zip(cross(normal, tangent)) {
            if fields.contains_key(*key) {
                fields.insert((*key).to_string(), NifValue::Float(value));
            }
        }
    }
    out
}

fn ears(polygon: &[[f64; 3]], normal: [f64; 3]) -> Faces {
    let u = unit(cross(if normal[2].abs() < 0.9 { [0.0, 0.0, 1.0] } else { [1.0, 0.0, 0.0] }, normal));
    let v = cross(normal, u);
    let mut flat: Vec<[f64; 2]> = polygon.iter().map(|&p| [dot(p, u), dot(p, v)]).collect();
    let area = |a: [f64; 2], b: [f64; 2], c: [f64; 2]| (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
    let total: f64 = (1..flat.len().saturating_sub(1)).map(|k| area(flat[0], flat[k], flat[k + 1])).sum();
    if total < 0.0 {
        flat.iter_mut().for_each(|p| p[0] = -p[0]);
    }
    let mut left: Vec<usize> = (0..flat.len()).collect();
    let mut out = Vec::new();
    while left.len() > 3 {
        let n = left.len();
        let corner = |k: usize| [left[(k + n - 1) % n], left[k], left[(k + 1) % n]];
        let ear = (0..n).find(|&k| {
            let [a, b, c] = corner(k);
            area(flat[a], flat[b], flat[c]) > 1e-9
                && left.iter().filter(|i| ![a, b, c].contains(i)).all(|&i| {
                    let p = flat[i];
                    area(flat[a], flat[b], p) < -1e-9 || area(flat[b], flat[c], p) < -1e-9 || area(flat[c], flat[a], p) < -1e-9
                })
        });
        // Only points in a line are left: one goes without a triangle.
        let k = ear.unwrap_or(0);
        if ear.is_some() {
            out.push(corner(k));
        }
        left.remove(k);
    }
    if left.len() == 3 {
        out.push([left[0], left[1], left[2]]);
    }
    out
}

fn add_cover(nif: &mut NifFile, part: &str, cover: &Cover) -> Result<usize, String> {
    let id = *name_ids(nif).get(&cover.shape).ok_or_else(|| format!("{part}: no shape {}", cover.shape))?;
    let block = &nif.blocks[id];
    let skin = block.vertex_data().into_owned();
    let points = positions(&skin, name(block))?;
    let size = vertex_bytes(block, skin.len(), triangles(block).len());
    let worn = triangles(block);
    let under = |x: f64, y: f64| {
        let mut lowest: Option<(f64, NifValue)> = None;
        for &[i, j, k] in &worn {
            let [a, b, c] = [i, j, k].map(|v| points[v]);
            let area = |p: [f64; 2], q: [f64; 3], r: [f64; 3]| (q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0]);
            let whole = area([a[0], a[1]], b, c);
            if whole.abs() < 1e-9 {
                continue;
            }
            let at = [x, y];
            let [u, v, w] = [area(at, b, c) / whole, area(at, c, a) / whole, area(at, a, b) / whole];
            let z = u * a[2] + v * b[2] + w * c[2];
            if u >= 0.0 && v >= 0.0 && w >= 0.0 && lowest.as_ref().is_none_or(|(low, _)| z < *low) {
                let edge = if u + v > 0.0 { lerp(&skin[i], &skin[j], v / (u + v)) } else { skin[i].clone() };
                lowest = Some((z, unit_frame(lerp(&edge, &skin[k], w))));
            }
        }
        lowest.map(|(_, vertex)| vertex).ok_or_else(|| format!("{part}: no skin at {x}, {y}"))
    };
    let (mut data, mut faces): (Vec<NifValue>, Faces) = (Vec::new(), Vec::new());
    for rows in &cover.patches {
        let columns = rows.first().map_or(0, Vec::len);
        if rows.len() < 2 || columns < 2 || rows.iter().any(|row| row.len() != columns) {
            return Err(format!("{part}: a patch's rows are not a grid"));
        }
        for pair in rows.windows(2) {
            for c in 0..columns - 1 {
                let quad = [pair[0][c], pair[0][c + 1], pair[1][c + 1], pair[1][c]];
                let middle = [0, 1].map(|k| quad.iter().map(|p| p[k]).sum::<f64>() / 4.0);
                let first = data.len();
                for p in quad {
                    // Each quad has its own corners, sampled a hair inside it: a texture seam may run along its edge.
                    let [x, y] = [0, 1].map(|k| p[k] + 0.02 * (middle[k] - p[k]) + cover.skin[k]);
                    data.push(moved(&under(x, y)?, p, None));
                }
                for [x, y, z] in [[0, 1, 2], [0, 2, 3]] {
                    let [a, b, c] = [x, y, z].map(|k| quad[k]);
                    let up = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]) > 0.0;
                    faces.push(if up { [x, z, y] } else { [x, y, z] }.map(|k| k + first));
                }
            }
        }
    }
    let node = match name_ids(nif).get(part) {
        Some(_) => return Err(format!("{part}: the model already has it")),
        None => add_node(nif, part, [0.0; 3], (0, [0.0; 3])).0,
    };
    // NiAVObject's hidden bit: the gear is down at rest.
    nif.blocks[node].set_field("Flags", NifValue::UInt(15));
    let from = nif.clone();
    let clone = copy_blocks(&from, &[id], nif, Some(node))[&id];
    fill(&mut nif.blocks[clone], &format!("{part}:0"), data, &faces, size);
    Ok(faces.len())
}
