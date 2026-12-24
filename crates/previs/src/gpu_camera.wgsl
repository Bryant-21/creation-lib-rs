struct Params {
    dims: vec3<u32>,
    groups_x: u32,
    blocks: vec3<u32>,
    count: u32,
}
@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var<storage, read> lookup: array<u32>;
@group(0) @binding(2) var<storage, read> touched: array<u32>;
@group(0) @binding(3) var<storage, read> cells: array<u32>;
@group(0) @binding(4) var<storage, read_write> runs: array<u32>;

const NONE = 0xffffffffu;
const AIR = 0x80000000u;
var<workgroup> halo: array<u32, 4096>;
const steps = array<i32, 6>(-1, 1, -16, 16, -256, 256);

fn cell(at: vec3<i32>) -> u32 {
    if any(at < vec3<i32>(0)) || any(vec3<u32>(at) >= p.dims) { return NONE; }
    let b = vec3<u32>(at) >> vec3<u32>(3);
    let slot = lookup[(b.z * p.blocks.y + b.y) * p.blocks.x + b.x];
    if (slot & AIR) != 0u { return slot & ~AIR; }
    let local = vec3<u32>(at) & vec3<u32>(7);
    let i = local.z * 64u + local.y * 8u + local.x;
    return ((cells[slot * 128u + i / 4u] >> ((i & 3u) * 8u)) & 255u) - 1u;
}

fn choices(index: i32) -> vec2<u32> {
    if halo[index] != NONE { return vec2<u32>(halo[index] + 1u, 0u); }
    var selected = array<u32, 6>();
    var size = 0u;
    var packed = vec2<u32>(0);
    for (var dir = 0u; dir < 6u; dir++) {
        let c = halo[index + steps[dir]];
        if c == NONE { continue; }
        var duplicate = false;
        for (var j = 0u; j < size; j++) { duplicate = duplicate || selected[j] == c; }
        if !duplicate {
            selected[size] = c;
            packed[size / 4u] |= (c + 1u) << ((size % 4u) * 8u);
            size++;
        }
    }
    if size > 0u { return packed; }

    // The closest open voxel's penultimate step is a BFS seed. At equal distance,
    // CPU seed order is z/y/x, then its first open neighbour in steps order.
    for (var distance = 2i; distance <= 4i; distance++) {
        var best = 0x7fffffffi;
        var winner = NONE;
        for (var z = -distance; z <= distance; z++) {
            let rem = distance - abs(z);
            for (var y = -rem; y <= rem; y++) {
                let ax = rem - abs(y);
                for (var x = -ax; x <= ax; x += max(1i, 2i * ax)) {
                    let open = index + x + y * 16i + z * 256i;
                    let c = halo[open];
                    if c == NONE { continue; }
                    let delta = vec3<i32>(x, y, z);
                    for (var axis = 0u; axis < 3u; axis++) {
                        if delta[axis] == 0i { continue; }
                        let dir = axis * 2u + select(0u, 1u, delta[axis] > 0i);
                        let seed = open - steps[dir];
                        let key = seed * 8i + i32(dir);
                        if key < best { best = key; winner = c; }
                    }
                }
            }
        }
        if winner != NONE { return vec2<u32>(winner + 1u, 0u); }
    }
    return vec2<u32>(0);
}

@compute @workgroup_size(128)
fn main(@builtin(workgroup_id) group: vec3<u32>, @builtin(local_invocation_index) lane: u32) {
    let slot = group.y * p.groups_x + group.x;
    if slot >= p.count { return; }
    let b = touched[slot];
    let origin = vec3<i32>(vec3<u32>(b % p.blocks.x, (b / p.blocks.x) % p.blocks.y, b / (p.blocks.x * p.blocks.y)) * 8u);
    for (var i = lane; i < 4096u; i += 128u) {
        let xyz = vec3<i32>(i32(i & 15u), i32((i >> 4u) & 15u), i32(i >> 8u));
        halo[i] = cell(origin + xyz - vec3<i32>(4));
    }
    workgroupBarrier();
    var owned = array<vec2<u32>, 4>();
    for (var j = 0u; j < 4u; j++) {
        let i = lane + j * 128u;
        let h = 1092u + (i & 7u) + ((i >> 3u) & 7u) * 16u + (i >> 6u) * 256u;
        owned[j] = choices(i32(h));
    }
    workgroupBarrier();
    for (var j = 0u; j < 4u; j++) {
        let i = lane + j * 128u;
        halo[i * 2u] = owned[j].x;
        halo[i * 2u + 1u] = owned[j].y;
    }
    workgroupBarrier();
    var codes = 0u;
    var changes = 0u;
    for (var j = 0u; j < 4u; j++) {
        let i = (lane * 4u + j) * 2u;
        let first = halo[i];
        let rest = halo[i + 1u];
        let code = select(first, 255u, first > 255u || rest != 0u);
        codes |= code << (j * 8u);
        if (i & 15u) == 0u {
            changes |= 1u << j;
        } else if first != halo[i - 2u] || rest != halo[i - 1u] {
            changes |= 1u << j;
        }
    }
    runs[slot * 144u + lane] = codes;
    workgroupBarrier();
    halo[lane] = changes;
    workgroupBarrier();
    if lane < 16u {
        var mask = 0u;
        for (var j = 0u; j < 8u; j++) { mask |= halo[lane * 8u + j] << (j * 4u); }
        runs[slot * 144u + 128u + lane] = mask;
    }
}
