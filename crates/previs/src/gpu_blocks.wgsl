// Cell labels of 8x8x8 occupancy blocks: the GPU twin of `label_block` in
// umbra_solve.rs (as `Occupancy::block_cells` calls it). Integers only, so the
// labels are exact: each 6-connected empty component converges to its smallest
// voxel index, which is the voxel `label_block`'s scan starts it from, and
// components are numbered in that order. A component off every block face with
// fewer than `min_cell_voxels` voxels is solid instead, as on the CPU.
// One workgroup per block; voxel `(z * 8 + y) * 8 + x`.

struct Params {
    blocks: u32,
    min_cell_voxels: u32,
    groups_x: u32,
    stride: u32,
}

@group(0) @binding(0) var<uniform> P: Params;
@group(0) @binding(1) var<storage, read> solid: array<u32>;
// Two u16 labels per word, 0xffff for solid; the block's cell count after them.
@group(0) @binding(2) var<storage, read_write> cells: array<u32>;

const NONE: u32 = 0xffffffffu;
const VOXELS: u32 = 512u;
const LABEL_WORDS: u32 = 257u;
var<workgroup> face_rows: array<u32, 48>;

var<workgroup> label: array<atomic<u32>, 512>;
var<workgroup> members: array<atomic<u32>, 512>;
var<workgroup> on_face: array<atomic<u32>, 512>;
var<workgroup> rank: array<u32, 512>;
var<workgroup> changed: atomic<u32>;
var<workgroup> again: u32;

@compute @workgroup_size(256)
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(local_invocation_index) li: u32) {
    let block = wg.y * P.groups_x + wg.x;
    let in_range = block < P.blocks;
    for (var k = 0u; k < 2u; k++) {
        let i = li + k * 256u;
        var empty = false;
        if in_range {
            empty = (solid[block * 16u + i / 32u] >> (i % 32u) & 1u) == 0u;
        }
        atomicStore(&label[i], select(NONE, i, empty));
        atomicStore(&members[i], 0u);
        atomicStore(&on_face[i], 0u);
    }
    workgroupBarrier();
    loop {
        if li == 0u {
            atomicStore(&changed, 0u);
        }
        workgroupBarrier();
        for (var k = 0u; k < 2u; k++) {
            let i = li + k * 256u;
            let own = atomicLoad(&label[i]);
            if own == NONE {
                continue;
            }
            var m = min(own, atomicLoad(&label[own]));
            let at = vec3<u32>(i % 8u, i / 8u % 8u, i / 64u);
            let strides = vec3<u32>(1u, 8u, 64u);
            for (var a = 0u; a < 3u; a++) {
                if at[a] > 0u {
                    m = min(m, atomicLoad(&label[i - strides[a]]));
                }
                if at[a] < 7u {
                    m = min(m, atomicLoad(&label[i + strides[a]]));
                }
            }
            if m < own {
                atomicMin(&label[i], m);
                atomicStore(&changed, 1u);
            }
        }
        workgroupBarrier();
        if li == 0u {
            again = atomicLoad(&changed);
        }
        if workgroupUniformLoad(&again) == 0u {
            break;
        }
    }
    for (var k = 0u; k < 2u; k++) {
        let i = li + k * 256u;
        let root = atomicLoad(&label[i]);
        if root != NONE {
            atomicAdd(&members[root], 1u);
            let at = vec3<u32>(i % 8u, i / 8u % 8u, i / 64u);
            if any(at == vec3<u32>(0u)) || any(at == vec3<u32>(7u)) {
                atomicStore(&on_face[root], 1u);
            }
        }
    }
    workgroupBarrier();
    if li == 0u {
        var next = 0u;
        for (var r = 0u; r < VOXELS; r++) {
            rank[r] = NONE;
            if atomicLoad(&label[r]) == r && (atomicLoad(&on_face[r]) != 0u || atomicLoad(&members[r]) >= P.min_cell_voxels) {
                rank[r] = next;
                next++;
            }
        }
        if in_range {
            cells[block * P.stride + 256u] = next;
        }
    }
    workgroupBarrier();
    if !in_range {
        return;
    }
    let i = li * 2u;
    var pair = 0u;
    for (var k = 0u; k < 2u; k++) {
        let root = atomicLoad(&label[i + k]);
        var cell = 0xffffu;
        if root != NONE && rank[root] != NONE {
            cell = rank[root];
        }
        pair = pair | cell << (16u * k);
    }
    cells[block * P.stride + li] = pair;
    if P.stride > LABEL_WORDS {
        if li < 48u {
            let face = li / 8u;
            let axis = face / 2u;
            let layer = (face % 2u) * 7u;
            let v = li % 8u;
            var mask = 0u;
            var first = 0xffffu;
            for (var u = 0u; u < 8u; u++) {
                var pos = vec3<u32>(u, v, layer);
                if axis == 0u { pos = vec3<u32>(layer, u, v); }
                if axis == 1u { pos = vec3<u32>(u, layer, v); }
                let root = atomicLoad(&label[pos.x + 8u * pos.y + 64u * pos.z]);
                if root != NONE {
                    let cell = rank[root];
                    mask |= 1u << u;
                    if first == 0xffffu { first = cell; }
                    if first != cell { first = 0xfffeu; }
                }
            }
            face_rows[li] = (first << 8u) | mask;
        }
        workgroupBarrier();
        if li < 6u {
            var masks = vec2<u32>(0u);
            var first = 0xffffu;
            for (var v = 0u; v < 8u; v++) {
                let row = face_rows[li * 8u + v];
                let cell = row >> 8u;
                masks[v / 4u] |= (row & 255u) << ((v % 4u) * 8u);
                if cell != 0xffffu {
                    if first == 0xffffu { first = cell; }
                    if first != cell { first = 0xfffeu; }
                }
            }
            let dst = block * P.stride + LABEL_WORDS + li * 3u;
            cells[dst] = masks.x;
            cells[dst + 1u] = masks.y;
            cells[dst + 2u] = first;
        }
    }
}
