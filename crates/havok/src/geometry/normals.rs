/// Smooth per-vertex normals, weighted by triangle area. Zero-area triangles are skipped.
/// Isolated vertices (no incident triangle) get `[0.0, 0.0, 1.0]`.
pub fn compute_normals(vertices: &[[f32; 3]], triangles: &[[u32; 3]]) -> Vec<[f32; 3]> {
    let n = vertices.len();
    let mut accum = vec![[0.0f32; 3]; n];

    for tri in triangles {
        let [ai, bi, ci] = [tri[0] as usize, tri[1] as usize, tri[2] as usize];
        if ai >= n || bi >= n || ci >= n {
            continue;
        }
        let a = vertices[ai];
        let b = vertices[bi];
        let c = vertices[ci];
        let ab = sub(b, a);
        let ac = sub(c, a);
        let wn = crate::math::cross(ab, ac);
        accum[ai] = add(accum[ai], wn);
        accum[bi] = add(accum[bi], wn);
        accum[ci] = add(accum[ci], wn);
    }

    accum
        .iter()
        .map(|&n| {
            let len = length(n);
            if len > 1e-10 {
                scale(n, 1.0 / len)
            } else {
                [0.0, 0.0, 1.0]
            }
        })
        .collect()
}

pub fn compute_flat_normals(vertices: &[[f32; 3]], triangles: &[[u32; 3]]) -> Vec<[f32; 3]> {
    let n = vertices.len();
    triangles
        .iter()
        .map(|tri| {
            let [ai, bi, ci] = [tri[0] as usize, tri[1] as usize, tri[2] as usize];
            if ai >= n || bi >= n || ci >= n {
                return [0.0, 0.0, 1.0];
            }
            let ab = sub(vertices[bi], vertices[ai]);
            let ac = sub(vertices[ci], vertices[ai]);
            let wn = crate::math::cross(ab, ac);
            let len = length(wn);
            if len > 1e-10 {
                scale(wn, 1.0 / len)
            } else {
                [0.0, 0.0, 1.0]
            }
        })
        .collect()
}

#[inline]
fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
#[inline]
fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
#[inline]
fn scale(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
#[inline]
fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
#[inline]
fn length(a: [f32; 3]) -> f32 {
    dot(a, a).sqrt()
}
