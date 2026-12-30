// Occupancy voxelization: the GPU twin of `Occupancy::add_triangle` in umbra_solve.rs.
//
// Bit parity with the CPU rests on three rules (proof in gpu.rs):
// - every f32 add, sub and mul goes through `r`, an XOR with a runtime zero, so no
//   compiler can fuse it into an FMA or reorder it; WGSL rounds these exactly;
// - the host only sends triangles whose every intermediate is a multiple of 2^-125,
//   so no value is subnormal and flush-to-zero never fires;
// - the one division (`plane_at`) is done in integers, correctly rounded.
// A column the proof does not cover flags its triangle for the CPU.

struct Params {
    zero: u32,
    tri_count: u32,
    total_cols: u32,
    groups_x: u32,
    voxel: f32,
    inv_voxel: f32,
    half: f32,
    block_shift: u32,
    ox: i32,
    oy: i32,
    oz: i32,
    bdx: u32,
    bdy: u32,
    bdz: u32,
    _pad0: u32,
    _pad1: u32,
}

@group(0) @binding(0) var<uniform> P: Params;
@group(0) @binding(1) var<storage, read> tris: array<u32>;
@group(0) @binding(2) var<storage, read> starts: array<u32>;
@group(0) @binding(3) var<storage, read_write> bits: array<atomic<u32>>;
@group(0) @binding(4) var<storage, read_write> fallback: array<atomic<u32>>;

const TRI_WORDS: u32 = 24u;

fn r(x: f32) -> f32 {
    return bitcast<f32>(bitcast<u32>(x) ^ P.zero);
}

fn sub3(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(r(a.x - b.x), r(a.y - b.y), r(a.z - b.z));
}

fn cross3(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        r(r(a.y * b.z) - r(a.z * b.y)),
        r(r(a.z * b.x) - r(a.x * b.z)),
        r(r(a.x * b.y) - r(a.y * b.x)),
    );
}

fn dot3(a: vec3<f32>, b: vec3<f32>) -> f32 {
    return r(r(r(a.x * b.x) + r(a.y * b.y)) + r(a.z * b.z));
}

fn separated(axis: vec3<f32>, v0: vec3<f32>, v1: vec3<f32>, v2: vec3<f32>, h: f32) -> bool {
    let p0 = dot3(v0, axis);
    let p1 = dot3(v1, axis);
    let p2 = dot3(v2, axis);
    let radius = r(r(r(h * abs(axis.x)) + r(h * abs(axis.y))) + r(h * abs(axis.z)));
    return min(min(p0, p1), p2) > radius || max(max(p0, p1), p2) < -radius;
}

fn overlaps(t0: vec3<f32>, t1: vec3<f32>, t2: vec3<f32>, centre: vec3<f32>, h: f32) -> bool {
    let v0 = sub3(t0, centre);
    let v1 = sub3(t1, centre);
    let v2 = sub3(t2, centre);
    let e0 = sub3(v1, v0);
    let e1 = sub3(v2, v1);
    let e2 = sub3(v0, v2);
    for (var a = 0u; a < 3u; a++) {
        let lo = min(min(v0[a], v1[a]), v2[a]);
        let hi = max(max(v0[a], v1[a]), v2[a]);
        if lo > h || hi < -h {
            return false;
        }
    }
    let normal = cross3(e0, e1);
    if any(normal != vec3<f32>(0.0)) && separated(normal, v0, v1, v2, h) {
        return false;
    }
    let edges = array<vec3<f32>, 3>(e0, e1, e2);
    for (var a = 0u; a < 3u; a++) {
        var unit = vec3<f32>(0.0);
        unit[a] = 1.0;
        for (var e = 0u; e < 3u; e++) {
            let axis = cross3(unit, edges[e]);
            if any(axis != vec3<f32>(0.0)) && separated(axis, v0, v1, v2, h) {
                return false;
            }
        }
    }
    return true;
}

// Correctly rounded (nearest-even) a / b on f32 bits. `ok` is false when an input is
// not a finite normal or zero numerator, or the quotient is outside [2^-97, 2^30) and
// not zero: then later steps could meet subnormals or leave i32.
struct Quotient {
    value: f32,
    ok: bool,
}

fn divide(a: u32, b: u32) -> Quotient {
    let sign = (a ^ b) & 0x80000000u;
    let ea = i32((a >> 23u) & 0xffu);
    let eb = i32((b >> 23u) & 0xffu);
    if ea == 0 && (a & 0x7fffffu) == 0u && eb != 0 && eb != 255 {
        return Quotient(bitcast<f32>(sign), true);
    }
    if ea == 0 || ea == 255 || eb == 0 || eb == 255 {
        return Quotient(0.0, false);
    }
    var ma = (a & 0x7fffffu) | 0x800000u;
    let mb = (b & 0x7fffffu) | 0x800000u;
    var e = ea - eb + 127;
    if ma < mb {
        ma = ma << 1u;
        e = e - 1;
    }
    // ma / mb is in [1, 2): 24 quotient bits and one round bit, remainder sticky.
    var q = 0u;
    var rem = ma;
    for (var i = 0u; i < 25u; i++) {
        q = q << 1u;
        if rem >= mb {
            rem = rem - mb;
            q = q | 1u;
        }
        rem = rem << 1u;
    }
    let round_bit = q & 1u;
    q = q >> 1u;
    if round_bit == 1u && (rem != 0u || (q & 1u) == 1u) {
        q = q + 1u;
        if q == 0x1000000u {
            q = q >> 1u;
            e = e + 1;
        }
    }
    if e < 127 - 97 || e >= 127 + 30 {
        return Quotient(0.0, false);
    }
    return Quotient(bitcast<f32>(sign | (u32(e) << 23u) | (q & 0x7fffffu)), true);
}

fn tri_f(base: u32, i: u32) -> f32 {
    return bitcast<f32>(tris[base + i]);
}

fn tri_vec(base: u32, i: u32) -> vec3<f32> {
    return vec3<f32>(tri_f(base, i), tri_f(base, i + 1u), tri_f(base, i + 2u));
}

fn tri_i(base: u32, i: u32) -> i32 {
    return bitcast<i32>(tris[base + i]);
}

// One column of a triangle and the voxels `[first, end)` along `axis` its plane crosses there.
struct Column {
    t0: vec3<f32>,
    t1: vec3<f32>,
    t2: vec3<f32>,
    triangle: u32,
    axis: u32,
    ua: u32,
    va: u32,
    u: i32,
    v: i32,
    lo: i32,
    first: i32,
    end: i32,
}

fn column(gid: u32) -> Column {
    var out: Column;
    var low_t = 0u;
    var high_t = P.tri_count;
    while high_t - low_t > 1u {
        let mid = (low_t + high_t) / 2u;
        if starts[mid] <= gid {
            low_t = mid;
        } else {
            high_t = mid;
        }
    }
    let t = low_t;
    let base = t * TRI_WORDS;
    let t0 = tri_vec(base, 0u);
    let t1 = tri_vec(base, 3u);
    let t2 = tri_vec(base, 6u);
    let normal = tri_vec(base, 9u);
    let offset = tri_f(base, 12u);
    let axis = tris[base + 13u];
    let lo = vec3<i32>(tri_i(base, 14u), tri_i(base, 15u), tri_i(base, 16u));
    let hi = vec3<i32>(tri_i(base, 17u), tri_i(base, 18u), tri_i(base, 19u));
    var ua = 0u;
    var va = 1u;
    if axis == 0u {
        ua = 1u;
        va = 2u;
    } else if axis == 1u {
        va = 2u;
    }
    let col = gid - starts[t];
    let width = u32(hi[ua] - lo[ua]);
    let u = lo[ua] + i32(col % width);
    let v = lo[va] + i32(col / width);
    let voxel = P.voxel;
    let u0 = r(f32(u) * voxel);
    let v0 = r(f32(v) * voxel);
    let u1 = r(u0 + voxel);
    let v1 = r(v0 + voxel);
    let nu = normal[ua];
    let nv = normal[va];
    let na = bitcast<u32>(normal[axis]);
    let corners = array<vec2<f32>, 4>(vec2<f32>(u0, v0), vec2<f32>(u1, v0), vec2<f32>(u0, v1), vec2<f32>(u1, v1));
    var low = bitcast<f32>(0x7f800000u);
    var high = -low;
    for (var c = 0u; c < 4u; c++) {
        let num = r(r(offset - r(nu * corners[c].x)) - r(nv * corners[c].y));
        let q = divide(bitcast<u32>(num), na);
        if !q.ok {
            atomicStore(&fallback[t], 1u);
            return out;
        }
        low = min(low, q.value);
        high = max(high, q.value);
    }
    let from_f = max(r(floor(r(low * P.inv_voxel)) - 1.0), f32(lo[axis]));
    if from_f >= f32(hi[axis]) {
        return out;
    }
    let first = i32(from_f);
    let end = i32(max(min(r(floor(r(high * P.inv_voxel)) + 2.0), f32(hi[axis])), f32(first)));
    return Column(t0, t1, t2, t, axis, ua, va, u, v, lo[axis], first, end);
}

fn voxel_at(c: Column, w: i32) -> vec3<i32> {
    var at = vec3<i32>(0);
    at[c.axis] = w;
    at[c.ua] = c.u;
    at[c.va] = c.v;
    return at;
}

fn touches(c: Column, at: vec3<i32>) -> bool {
    let centre = vec3<f32>(
        r(r(f32(at.x) * P.voxel) + P.half),
        r(r(f32(at.y) * P.voxel) + P.half),
        r(r(f32(at.z) * P.voxel) + P.half),
    );
    return overlaps(c.t0, c.t1, c.t2, centre, P.half);
}

@compute @workgroup_size(256)
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(local_invocation_index) li: u32) {
    let gid = (wg.y * P.groups_x + wg.x) * 256u + li;
    if gid >= P.total_cols {
        return;
    }
    let c = column(gid);
    let origin = vec3<i32>(P.ox, P.oy, P.oz);
    let block = 1u << P.block_shift;
    let extent = vec3<i32>(vec3<u32>(P.bdx, P.bdy, P.bdz) << vec3<u32>(P.block_shift));
    let block_words = (block * block * block) / 32u;
    for (var w = c.first; w < c.end; w++) {
        let at = voxel_at(c, w);
        let local = at - origin;
        if any(local < vec3<i32>(0)) || any(local >= extent) {
            continue;
        }
        if touches(c, at) {
            let l = vec3<u32>(local);
            let b = l >> vec3<u32>(P.block_shift);
            let m = l & vec3<u32>(block - 1u);
            let block_index = (b.z * P.bdy + b.y) * P.bdx + b.x;
            let bit = (m.z * block + m.y) * block + m.x;
            atomicOr(&bits[block_index * block_words + bit / 32u], 1u << (bit % 32u));
        }
    }
}

// Per column, the voxels its triangle touches: a mask over 8 of them above how far the first lies from the
// triangle's low bound. `bits` holds one word per column.
@compute @workgroup_size(256)
fn hits(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= P.total_cols {
        return;
    }
    let c = column(id.x);
    if c.end - c.first > 8 {
        atomicStore(&fallback[c.triangle], 1u);
        return;
    }
    var mask = 0u;
    for (var w = c.first; w < c.end; w++) {
        if touches(c, voxel_at(c, w)) {
            mask |= 1u << u32(w - c.first);
        }
    }
    atomicStore(&bits[id.x], mask | u32(c.first - c.lo) << 8u);
}

// Test entry: `divide` on (numerator, denominator) bit pairs in `tris`, results as
// (quotient bits, ok) pairs in `bits`.
@compute @workgroup_size(256)
fn check_divide(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    if i >= P.total_cols {
        return;
    }
    let q = divide(tris[2u * i], tris[2u * i + 1u]);
    atomicStore(&bits[2u * i], bitcast<u32>(q.value));
    atomicStore(&bits[2u * i + 1u], u32(q.ok));
}
