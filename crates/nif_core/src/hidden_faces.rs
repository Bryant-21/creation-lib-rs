//! Faces nobody can see from outside the model. Rays go out of sample points on each face over the half of the sky the face
//! looks at; a face is hidden when every ray first meets a face turned toward the viewer at its far end.
//! The game draws only the front of a face (the side `(v1 - v0) x (v2 - v0)` points to) unless its shader is double sided.
//! Shapes with an alpha property neither hide anything (what their texture cuts out shows through) nor lose faces.
//! Skinned shapes are left out, since their vertices sit in bind space.

use crate::model::{NifBlock, NifFile, NifValue};
use crate::schema::SCHEMA;

const SLSF2_DOUBLE_SIDED: u64 = 1 << 4;
const DIRECTIONS: usize = 512;
const MIN_FACING: f64 = 0.05;

type V = [f64; 3];

pub(crate) struct ShapeFaces {
    pub shape_id: usize,
    pub name: String,
    pub triangles: usize,
    pub hidden: Vec<usize>,
    pub skipped: Option<&'static str>,
}

struct Face {
    corners: [V; 3],
    normal: V,
    double_sided: bool,
}

pub(crate) fn hidden_faces(nif: &NifFile) -> Vec<ShapeFaces> {
    let parents = nif.parent_map();
    let mut shapes = Vec::new();
    let mut faces = Vec::new();
    let mut owners = Vec::new();
    for shape in &nif.blocks {
        let modern = SCHEMA.is_subtype_of(&shape.type_name, "BSTriShape");
        if !modern && shape.type_name != "NiTriShape" {
            continue;
        }
        let data = if modern {
            Some(shape)
        } else {
            reference(nif, shape.get_field("Data")).filter(|data| data.type_name == "NiTriShapeData")
        };
        let Some(data) = data else { continue };
        let geometry = crate::processors::tangent_geometry(data);
        let name = match shape.get_field("Name") {
            Some(NifValue::String(name) | NifValue::Char(name)) => name.clone(),
            _ => String::new(),
        };
        let skipped = if ["Skin", "Skin Instance"].iter().any(|f| reference(nif, shape.get_field(f)).is_some()) {
            Some("skinned")
        } else if has_alpha(nif, shape) {
            Some("alpha")
        } else {
            None
        };
        let index = shapes.len();
        shapes.push(ShapeFaces { shape_id: shape.block_id, name, triangles: geometry.triangles.len(), hidden: Vec::new(), skipped });
        if skipped.is_some() {
            continue;
        }
        let world = nif.world_transform_in(&parents, shape.block_id);
        let double_sided = double_sided(nif, shape);
        let points: Vec<V> = geometry.positions.iter().map(|p| world.apply([p[0] as f64, p[1] as f64, p[2] as f64])).collect();
        for (t, tri) in geometry.triangles.iter().enumerate() {
            let Some(corners) = tri.iter().map(|&i| points.get(i as usize).copied()).collect::<Option<Vec<_>>>() else {
                continue;
            };
            let corners = [corners[0], corners[1], corners[2]];
            let normal = cross(sub(corners[1], corners[0]), sub(corners[2], corners[0]));
            if length(normal) < 1e-12 {
                continue;
            }
            faces.push(Face { corners, normal: scale(normal, 1.0 / length(normal)), double_sided });
            owners.push((index, t));
        }
    }
    if faces.is_empty() {
        return shapes;
    }
    let bvh = Bvh::new(&faces);
    let size = bvh.nodes[0].1.iter().zip(&bvh.nodes[0].0).map(|(h, l)| h - l).fold(0.0, f64::max);
    let lift = size * 1e-4;
    let step = size / 40.0;
    let ways = sky();
    for (k, face) in faces.iter().enumerate() {
        if !seen(face, k, &bvh, &ways, lift, step) {
            let (shape, triangle) = owners[k];
            shapes[shape].hidden.push(triangle);
        }
    }
    shapes
}

fn seen(face: &Face, own: usize, bvh: &Bvh, ways: &[V], lift: f64, step: f64) -> bool {
    let sides: &[f64] = if face.double_sided { &[1.0, -1.0] } else { &[1.0] };
    for &side in sides {
        let normal = scale(face.normal, side);
        let mut toward: Vec<(f64, V)> =
            ways.iter().map(|w| (dot(*w, normal), *w)).filter(|(facing, _)| *facing > MIN_FACING).collect();
        toward.sort_by(|a, b| b.0.total_cmp(&a.0));
        for point in samples(face, step) {
            let start = add(point, scale(normal, lift));
            if toward.iter().any(|(_, way)| !bvh.blocked(start, *way, own)) {
                return true;
            }
        }
    }
    false
}

fn samples(face: &Face, step: f64) -> Vec<V> {
    let [a, b, c] = face.corners;
    let centroid = scale(add(add(a, b), c), 1.0 / 3.0);
    let longest = [sub(b, a), sub(c, b), sub(a, c)].iter().map(|e| length(*e)).fold(0.0, f64::max);
    let n = ((longest / step).ceil() as usize).clamp(1, 12);
    let mut out = vec![centroid];
    if n > 1 {
        for i in 0..n {
            for j in 0..n - i {
                let (u, v) = ((i as f64 + 1.0 / 3.0) / n as f64, (j as f64 + 1.0 / 3.0) / n as f64);
                let p = add(add(scale(a, 1.0 - u - v), scale(b, u)), scale(c, v));
                out.push(add(scale(p, 0.98), scale(centroid, 0.02)));
            }
        }
    }
    for corner in [a, b, c] {
        out.push(add(scale(corner, 0.1), scale(centroid, 0.9)));
    }
    out
}

fn sky() -> Vec<V> {
    let golden = std::f64::consts::PI * (3.0 - 5f64.sqrt());
    (0..DIRECTIONS)
        .map(|i| {
            let z = 1.0 - 2.0 * (i as f64 + 0.5) / DIRECTIONS as f64;
            let r = (1.0 - z * z).sqrt();
            let a = golden * i as f64;
            [r * a.cos(), r * a.sin(), z]
        })
        .collect()
}

fn reference<'a>(nif: &'a NifFile, value: Option<&NifValue>) -> Option<&'a NifBlock> {
    match value? {
        NifValue::Ref(id) if *id >= 0 => nif.blocks.get(*id as usize),
        _ => None,
    }
}

fn has_alpha(nif: &NifFile, shape: &NifBlock) -> bool {
    if reference(nif, shape.get_field("Alpha Property")).is_some() {
        return true;
    }
    match shape.get_field("Properties") {
        Some(NifValue::Array(list)) => {
            list.iter().any(|p| reference(nif, Some(p)).is_some_and(|b| b.type_name == "NiAlphaProperty"))
        }
        _ => false,
    }
}

// shortcut: only the BSShaderProperty flag is read; a legacy NiStencilProperty's two-sided mode counts as one sided.
fn double_sided(nif: &NifFile, shape: &NifBlock) -> bool {
    reference(nif, shape.get_field("Shader Property"))
        .and_then(|shader| match shader.get_field("Shader Flags 2") {
            Some(NifValue::UInt(flags)) => Some(flags & SLSF2_DOUBLE_SIDED != 0),
            _ => None,
        })
        .unwrap_or(false)
}

/// A bounding volume tree over the faces, for "does anything turned toward the viewer lie on this ray".
struct Bvh<'a> {
    faces: &'a [Face],
    order: Vec<usize>,
    /// (low, high, first child or first face, count of faces; 0 = inner node with children at first and first + 1)
    nodes: Vec<(V, V, usize, usize)>,
}

impl<'a> Bvh<'a> {
    fn new(faces: &'a [Face]) -> Self {
        let mut bvh = Bvh { faces, order: (0..faces.len()).collect(), nodes: Vec::new() };
        let centres: Vec<V> = faces.iter().map(|f| scale(add(add(f.corners[0], f.corners[1]), f.corners[2]), 1.0 / 3.0)).collect();
        bvh.nodes.push(([0.0; 3], [0.0; 3], 0, 0));
        let mut stack = vec![(0usize, 0usize, faces.len())];
        while let Some((node, first, count)) = stack.pop() {
            let (low, high) = bvh.bounds(&bvh.order[first..first + count]);
            if count <= 4 {
                bvh.nodes[node] = (low, high, first, count);
                continue;
            }
            let axis = (0..3).max_by(|&a, &b| (high[a] - low[a]).total_cmp(&(high[b] - low[b]))).unwrap_or(0);
            bvh.order[first..first + count].sort_by(|&a, &b| centres[a][axis].total_cmp(&centres[b][axis]));
            let child = bvh.nodes.len();
            bvh.nodes.push(([0.0; 3], [0.0; 3], 0, 0));
            bvh.nodes.push(([0.0; 3], [0.0; 3], 0, 0));
            bvh.nodes[node] = (low, high, child, 0);
            let half = count / 2;
            stack.push((child, first, half));
            stack.push((child + 1, first + half, count - half));
        }
        bvh
    }

    fn bounds(&self, faces: &[usize]) -> (V, V) {
        let mut low = [f64::INFINITY; 3];
        let mut high = [f64::NEG_INFINITY; 3];
        for &f in faces {
            for corner in &self.faces[f].corners {
                for i in 0..3 {
                    low[i] = low[i].min(corner[i]);
                    high[i] = high[i].max(corner[i]);
                }
            }
        }
        (low, high)
    }

    /// True when a face other than `own` lies on the ray and shows its drawn side to a viewer at the ray's far end.
    fn blocked(&self, start: V, way: V, own: usize) -> bool {
        let inverse = way.map(|w| 1.0 / w);
        let mut stack = vec![0usize];
        while let Some(node) = stack.pop() {
            let (low, high, first, count) = self.nodes[node];
            if !hits_box(start, inverse, low, high) {
                continue;
            }
            if count == 0 {
                stack.push(first);
                stack.push(first + 1);
                continue;
            }
            for &f in &self.order[first..first + count] {
                let face = &self.faces[f];
                if f != own && (face.double_sided || dot(face.normal, way) > 0.0) && hits_face(start, way, face) {
                    return true;
                }
            }
        }
        false
    }
}

fn hits_box(start: V, inverse: V, low: V, high: V) -> bool {
    let (mut near, mut far) = (0.0f64, f64::INFINITY);
    for i in 0..3 {
        let (a, b) = ((low[i] - start[i]) * inverse[i], (high[i] - start[i]) * inverse[i]);
        near = near.max(a.min(b));
        far = far.min(a.max(b));
    }
    near <= far
}

fn hits_face(start: V, way: V, face: &Face) -> bool {
    let [a, b, c] = face.corners;
    let (e1, e2) = (sub(b, a), sub(c, a));
    let h = cross(way, e2);
    let det = dot(e1, h);
    if det.abs() < 1e-14 {
        return false;
    }
    let s = sub(start, a);
    let u = dot(s, h) / det;
    if !(0.0..=1.0).contains(&u) {
        return false;
    }
    let q = cross(s, e1);
    let v = dot(way, q) / det;
    v >= 0.0 && u + v <= 1.0 && dot(e2, q) / det > 1e-9
}

fn add(a: V, b: V) -> V {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn sub(a: V, b: V) -> V {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn scale(a: V, s: f64) -> V {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn dot(a: V, b: V) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: V, b: V) -> V {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn length(a: V) -> f64 {
    dot(a, a).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;

    fn add_box(nif: &mut NifFile, low: V, high: V, inward: bool) -> usize {
        let corner = |i: usize| -> NifValue {
            let p = [if i & 1 == 0 { low[0] } else { high[0] }, if i & 2 == 0 { low[1] } else { high[1] }, if i & 4 == 0 { low[2] } else { high[2] }];
            NifValue::Struct(IndexMap::from([("Vertex".to_string(), NifValue::Vec3([p[0] as f32, p[1] as f32, p[2] as f32]))]))
        };
        let quads = [[0, 2, 3, 1], [4, 5, 7, 6], [0, 1, 5, 4], [2, 6, 7, 3], [0, 4, 6, 2], [1, 3, 7, 5]];
        let mut tris = Vec::new();
        for q in quads {
            for t in [[q[0], q[1], q[2]], [q[0], q[2], q[3]]] {
                let t = if inward { [t[0], t[2], t[1]] } else { t };
                tris.push(NifValue::Struct(IndexMap::from([
                    ("v1".to_string(), NifValue::UInt(t[0] as u64)),
                    ("v2".to_string(), NifValue::UInt(t[1] as u64)),
                    ("v3".to_string(), NifValue::UInt(t[2] as u64)),
                ])));
            }
        }
        nif.add_block(
            "BSTriShape",
            Some(IndexMap::from([
                ("Vertex Data".to_string(), NifValue::Array((0..8).map(corner).collect())),
                ("Triangles".to_string(), NifValue::Array(tris)),
            ])),
        )
    }

    fn hidden_of(nif: &NifFile, shape: usize) -> usize {
        hidden_faces(nif).into_iter().find(|s| s.shape_id == shape).map(|s| s.hidden.len()).unwrap()
    }

    #[test]
    fn a_box_inside_a_box_is_hidden_and_the_outer_one_is_not() {
        let mut nif = NifFile::new("fo4");
        let outer = add_box(&mut nif, [-10.0; 3], [10.0; 3], false);
        let inner = add_box(&mut nif, [-2.0; 3], [2.0; 3], false);
        assert_eq!(hidden_of(&nif, outer), 0);
        assert_eq!(hidden_of(&nif, inner), 12);
    }

    #[test]
    fn a_shell_wound_inside_out_hides_nothing_and_a_lug_half_inside_loses_only_its_buried_faces() {
        let mut nif = NifFile::new("fo4");
        add_box(&mut nif, [-10.0; 3], [10.0; 3], true);
        let inner = add_box(&mut nif, [-2.0; 3], [2.0; 3], false);
        assert_eq!(hidden_of(&nif, inner), 0, "the game draws no back faces, so the shell is see-through from outside");

        let mut nif = NifFile::new("fo4");
        add_box(&mut nif, [-10.0; 3], [10.0; 3], false);
        // Sticks out of the +x wall: its -x end and the parts of its sides inside the wall are buried.
        let lug = add_box(&mut nif, [8.0, -1.0, -1.0], [14.0, 1.0, 1.0], false);
        let hidden = hidden_of(&nif, lug);
        assert_eq!(hidden, 2, "only the two triangles of the end inside the box");
    }
}
