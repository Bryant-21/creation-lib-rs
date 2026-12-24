//! MOPP (Memory Optimized Partial Polytope) bytecode compiler: a BVH decision tree over collision triangles compiled into
//! the bytecode Havok uses in Skyrim LE/SE and Fallout 3/NV. All arithmetic is `f64` (`crate::mopp` is the narrower `f32`
//! variant used by the `update-mopp-code` processor).

#[derive(Clone)]
struct TriInfo {
    output_id: u32,
    bbox_min: [f64; 3],
    bbox_max: [f64; 3],
    centroid: [f64; 3],
}

struct BvhNode {
    tris: Vec<TriInfo>,
    left: Option<Box<BvhNode>>,
    right: Option<Box<BvhNode>>,
    split_axis: usize,
    bbox_min: [f64; 3],
    bbox_max: [f64; 3],
}

/// Build MOPP bytecode for triangles in Havok space; returns `(bytes, origin, scale)`. `radius` is 0.005 for Skyrim SE and
/// 0.1 for Oblivion/FO3. `output_ids` are per-triangle ids, sequential by default.
pub fn compile_mopp(
    verts: &[[f64; 3]],
    triangles: &[[usize; 3]],
    radius: f64,
    output_ids: Option<&[u32]>,
) -> (Vec<u8>, [f64; 3], f64) {
    if triangles.is_empty() {
        return (Vec::new(), [0.0; 3], 0.0);
    }
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for tri in triangles {
        for &index in tri {
            for axis in 0..3 {
                lo[axis] = lo[axis].min(verts[index][axis]);
                hi[axis] = hi[axis].max(verts[index][axis]);
            }
        }
    }
    let origin = lo.map(|v| v - radius);
    let sizes = [0, 1, 2].map(|a| (hi[a] - lo[a]) + 2.0 * radius);
    let mut largest_dim = sizes[0].max(sizes[1]).max(sizes[2]);
    if largest_dim <= 0.0 {
        largest_dim = 1e-6;
    }
    let scale = 254.0 * 256.0 * 256.0 / largest_dim;

    let tri_data: Vec<TriInfo> = triangles
        .iter()
        .enumerate()
        .map(|(ti, tri)| {
            let (v0, v1, v2) = (verts[tri[0]], verts[tri[1]], verts[tri[2]]);
            let bbox_min = [0, 1, 2].map(|a| v0[a].min(v1[a]).min(v2[a]) - radius);
            let bbox_max = [0, 1, 2].map(|a| v0[a].max(v1[a]).max(v2[a]) + radius);
            TriInfo {
                output_id: output_ids.map_or(ti as u32, |ids| ids[ti]),
                bbox_min,
                bbox_max,
                centroid: [0, 1, 2].map(|a| (bbox_min[a] + bbox_max[a]) * 0.5),
            }
        })
        .collect();

    let root = build_bvh(tri_data, 0);
    let code = encode_node(&root, origin, largest_dim);
    (
        add_root_filters(code, origin, largest_dim, root.bbox_min, root.bbox_max),
        origin,
        scale,
    )
}

fn compute_bbox(tris: &[TriInfo]) -> ([f64; 3], [f64; 3]) {
    let min = [0, 1, 2].map(|a| tris.iter().map(|t| t.bbox_min[a]).fold(f64::INFINITY, f64::min));
    let max = [0, 1, 2].map(|a| tris.iter().map(|t| t.bbox_max[a]).fold(f64::NEG_INFINITY, f64::max));
    (min, max)
}

fn build_bvh(tris: Vec<TriInfo>, depth: usize) -> BvhNode {
    let (bbox_min, bbox_max) = compute_bbox(&tris);
    let mut node = BvhNode {
        tris: Vec::new(),
        left: None,
        right: None,
        split_axis: usize::MAX,
        bbox_min,
        bbox_max,
    };
    if tris.len() <= 1 || depth > 40 {
        node.tris = tris;
        return node;
    }
    let extents = [0, 1, 2].map(|a| bbox_max[a] - bbox_min[a]);
    let max_ext = extents[0].max(extents[1]).max(extents[2]);
    let tied: Vec<usize> = (0..3).filter(|a| (extents[*a] - max_ext).abs() < 1e-9).collect();
    let axis = tied[depth % tied.len()];

    let mut sorted = tris;
    sorted.sort_by(|a, b| a.centroid[axis].total_cmp(&b.centroid[axis]));
    let mid = (sorted.len() / 2).max(1);
    let right = sorted.split_off(mid);
    node.split_axis = axis;
    node.left = Some(Box::new(build_bvh(sorted, depth + 1)));
    node.right = Some(Box::new(build_bvh(right, depth + 1)));
    node
}

fn encode_bound_upper(bound_max: f64, origin_axis: f64, largest_dim: f64) -> u8 {
    (1.0 + 254.0 * (bound_max - origin_axis) / largest_dim)
        .floor()
        .clamp(0.0, 255.0) as u8
}

fn encode_bound_lower(bound_min: f64, origin_axis: f64, largest_dim: f64) -> u8 {
    (254.0 * (bound_min - origin_axis) / largest_dim)
        .floor()
        .clamp(0.0, 255.0) as u8
}

fn emit_leaf(output_id: u32) -> Vec<u8> {
    match output_id {
        0..=0x1F => vec![0x30 + output_id as u8],
        0x20..=0xFF => vec![0x50, output_id as u8],
        0x100..=0xFFFF => vec![0x51, (output_id >> 8) as u8, output_id as u8],
        _ => vec![
            0x52,
            (output_id >> 16) as u8,
            (output_id >> 8) as u8,
            output_id as u8,
        ],
    }
}

fn collect_leaves<'a>(node: &'a BvhNode, out: &mut Vec<&'a TriInfo>) {
    if node.left.is_none() && node.right.is_none() {
        out.extend(node.tris.iter());
        return;
    }
    if let Some(left) = &node.left {
        collect_leaves(left, out);
    }
    if let Some(right) = &node.right {
        collect_leaves(right, out);
    }
}

fn encode_node(node: &BvhNode, origin: [f64; 3], largest_dim: f64) -> Vec<u8> {
    let (Some(left), Some(right)) = (&node.left, &node.right) else {
        let mut code = Vec::new();
        for tri in &node.tris {
            for (a, &origin_a) in origin.iter().enumerate() {
                code.push(0x26 + a as u8);
                code.push(encode_bound_lower(tri.bbox_min[a], origin_a, largest_dim));
                code.push(encode_bound_upper(tri.bbox_max[a], origin_a, largest_dim));
            }
            code.extend(emit_leaf(tri.output_id));
        }
        return code;
    };
    let axis = node.split_axis;
    let left_code = encode_node(left, origin, largest_dim);
    let right_code = encode_node(right, origin, largest_dim);
    let bb = encode_bound_upper(left.bbox_max[axis], origin[axis], largest_dim);
    let aa = encode_bound_lower(right.bbox_min[axis], origin[axis], largest_dim);
    let right_offset = left_code.len();

    let mut code = Vec::new();
    if right_offset <= 255 {
        code.extend([0x10 + axis as u8, bb, aa, right_offset as u8]);
    } else if right_offset <= 65535 {
        code.extend([
            0x23 + axis as u8,
            bb,
            aa,
            0,
            0,
            (right_offset >> 8) as u8,
            right_offset as u8,
        ]);
    } else {
        // Subtree too large for a 16-bit jump: flatten to bare leaves.
        let mut leaves = Vec::new();
        collect_leaves(node, &mut leaves);
        for tri in leaves {
            code.extend(emit_leaf(tri.output_id));
        }
        return code;
    }
    code.extend(left_code);
    code.extend(right_code);
    code
}

/// Prefix the root bounding-box filters; the engine derives the quantisation
/// scale from them, so the largest axis must reach `0xFF`.
fn add_root_filters(
    code: Vec<u8>,
    origin: [f64; 3],
    largest_dim: f64,
    bbox_min: [f64; 3],
    bbox_max: [f64; 3],
) -> Vec<u8> {
    let mut filters: Vec<(u8, u8)> = (0..3)
        .map(|a| {
            (
                encode_bound_lower(bbox_min[a], origin[a], largest_dim),
                encode_bound_upper(bbox_max[a], origin[a], largest_dim),
            )
        })
        .collect();
    let max_hi = filters.iter().map(|f| f.1).max().unwrap_or(0);
    if max_hi < 0xFF
        && let Some(filter) = filters.iter_mut().find(|f| f.1 == max_hi)
    {
        filter.1 = 0xFF;
    }
    let mut prefix = Vec::with_capacity(9 + code.len());
    for (axis, (lo, hi)) in filters.into_iter().enumerate() {
        prefix.extend([0x26 + axis as u8, lo, hi]);
    }
    prefix.extend(code);
    prefix
}

const SPLIT_AXIS_NAMES: [&str; 13] = [
    "X", "Y", "Z", "YpZ", "nYpZ", "XpZ", "nXpZ", "XpY", "nXpY", "XpYpZ", "XpYnZ", "XnYpZ",
    "nXpYpZ",
];

fn derive_largest_dim(data: &[u8], origin: [f64; 3]) -> Option<f64> {
    let mut filters: Vec<(usize, u8, u8)> = Vec::new();
    let mut pos = 0;
    while pos + 2 < data.len() && filters.len() < 3 && (0x26..=0x28).contains(&data[pos]) {
        filters.push(((data[pos] - 0x26) as usize, data[pos + 1], data[pos + 2]));
        pos += 3;
    }
    filters.iter().find_map(|&(axis, lo, hi)| {
        (hi == 0xFF && lo == 0x00 && -2.0 * origin[axis] > 0.0).then(|| -2.0 * origin[axis])
    })
}

struct Disassembler<'a> {
    data: &'a [u8],
    origin: Option<[f64; 3]>,
    largest_dim: Option<f64>,
    lines: Vec<String>,
}

impl Disassembler<'_> {
    fn byte(&self, pos: usize) -> usize {
        self.data.get(pos).copied().unwrap_or(0) as usize
    }

    fn world(&self, axis: usize, bound: usize, upper: bool) -> String {
        let (Some(origin), Some(dim)) = (self.origin, self.largest_dim) else {
            return String::new();
        };
        if axis >= 3 {
            return String::new();
        }
        let value = if upper {
            (bound as f64 - 1.0) / 254.0 * dim + origin[axis]
        } else {
            bound as f64 / 254.0 * dim + origin[axis]
        };
        format!("={value:.4}")
    }

    fn walk(&mut self, mut pos: usize, end: usize, indent: usize) {
        let pad = "    ".repeat(indent);
        const AXES: [&str; 3] = ["X", "Y", "Z"];
        while pos < end && pos < self.data.len() {
            let op = self.data[pos] as usize;
            match op {
                0x01..=0x04 => {
                    let (xx, yy, zz) = (self.byte(pos + 1), self.byte(pos + 2), self.byte(pos + 3));
                    self.lines.push(format!(
                        "{pad}[{pos:04X}] RESCALE shift={op} sub=({xx:02X},{yy:02X},{zz:02X})"
                    ));
                    pos += 4;
                }
                0x05 => {
                    let target = pos + 2 + self.byte(pos + 1);
                    self.lines.push(format!("{pad}[{pos:04X}] JUMP -> {target:04X}"));
                    return;
                }
                0x06 => {
                    let cc = (self.byte(pos + 1) << 8) | self.byte(pos + 2);
                    self.lines
                        .push(format!("{pad}[{pos:04X}] JUMP -> {:04X}", pos + 3 + cc));
                    return;
                }
                0x09 => {
                    self.lines
                        .push(format!("{pad}[{pos:04X}] ADD_OUTPUT +0x{:02X}", self.byte(pos + 1)));
                    pos += 2;
                }
                0x0A => {
                    let ii = (self.byte(pos + 1) << 8) | self.byte(pos + 2);
                    self.lines.push(format!("{pad}[{pos:04X}] ADD_OUTPUT +0x{ii:04X}"));
                    pos += 3;
                }
                0x0B => {
                    let ii = (self.byte(pos + 1) << 24)
                        | (self.byte(pos + 2) << 16)
                        | (self.byte(pos + 3) << 8)
                        | self.byte(pos + 4);
                    self.lines.push(format!("{pad}[{pos:04X}] SET_OUTPUT 0x{ii:08X}"));
                    pos += 5;
                }
                0x10..=0x1C => {
                    let axis = op - 0x10;
                    let (bb, aa, cc) = (self.byte(pos + 1), self.byte(pos + 2), self.byte(pos + 3));
                    let right_start = pos + 4 + cc;
                    let name = SPLIT_AXIS_NAMES
                        .get(axis)
                        .map_or_else(|| format!("?{axis}"), |n| n.to_string());
                    let (w_hi, w_lo) = (self.world(axis, bb, true), self.world(axis, aa, false));
                    self.lines.push(format!(
                        "{pad}[{pos:04X}] SPLIT {name}  <{bb:02X}{w_hi} | >={aa:02X}{w_lo}"
                    ));
                    self.lines.push(format!("{pad}  if {name} < {bb:02X}{w_hi}:"));
                    self.walk(pos + 4, right_start, indent + 1);
                    self.lines.push(format!("{pad}  if {name} >= {aa:02X}{w_lo}:"));
                    self.walk(right_start, end, indent + 1);
                    return;
                }
                0x20..=0x22 => {
                    let axis = op - 0x20;
                    let (xx, cc) = (self.byte(pos + 1), self.byte(pos + 2));
                    let right_start = pos + 3 + cc;
                    let name = AXES[axis];
                    let w = self.world(axis, xx, true);
                    self.lines
                        .push(format!("{pad}[{pos:04X}] SPLIT {name}  bound={xx:02X}{w}"));
                    self.lines.push(format!("{pad}  if {name} < {xx:02X}{w}:"));
                    self.walk(pos + 3, right_start, indent + 1);
                    self.lines.push(format!("{pad}  if {name} >= {xx:02X}{w}:"));
                    self.walk(right_start, end, indent + 1);
                    return;
                }
                0x23..=0x25 => {
                    let axis = op - 0x23;
                    let (bb, aa) = (self.byte(pos + 1), self.byte(pos + 2));
                    let cc = (self.byte(pos + 3) << 8) | self.byte(pos + 4);
                    let dd = (self.byte(pos + 5) << 8) | self.byte(pos + 6);
                    let instr_end = pos + 7;
                    let (lo_start, hi_start) = (instr_end + cc, instr_end + dd);
                    let name = AXES[axis];
                    let (w_hi, w_lo) = (self.world(axis, bb, true), self.world(axis, aa, false));
                    self.lines.push(format!(
                        "{pad}[{pos:04X}] SPLIT16 {name}  <{bb:02X}{w_hi} | >={aa:02X}{w_lo}"
                    ));
                    self.lines.push(format!("{pad}  if {name} < {bb:02X}{w_hi}:"));
                    self.walk(lo_start, hi_start, indent + 1);
                    self.lines.push(format!("{pad}  if {name} >= {aa:02X}{w_lo}:"));
                    self.walk(hi_start, end, indent + 1);
                    return;
                }
                0x26..=0x28 => {
                    let axis = op - 0x26;
                    let (aa, bb) = (self.byte(pos + 1), self.byte(pos + 2));
                    let (w_lo, w_hi) = (self.world(axis, aa, false), self.world(axis, bb, true));
                    self.lines.push(format!(
                        "{pad}[{pos:04X}] FILTER {}  {aa:02X}{w_lo}..{bb:02X}{w_hi}",
                        AXES[axis]
                    ));
                    pos += 3;
                }
                0x29..=0x2B => {
                    let axis = op - 0x29;
                    let aa = (self.byte(pos + 1) << 16) | (self.byte(pos + 2) << 8) | self.byte(pos + 3);
                    let bb = (self.byte(pos + 4) << 16) | (self.byte(pos + 5) << 8) | self.byte(pos + 6);
                    self.lines.push(format!(
                        "{pad}[{pos:04X}] FILTER24 {}  {aa:06X}..{bb:06X}",
                        AXES[axis]
                    ));
                    pos += 7;
                }
                0x30..=0x4F => {
                    self.lines
                        .push(format!("{pad}[{pos:04X}] LEAF 0x{:08X}", op - 0x30));
                    pos += 1;
                }
                0x50 => {
                    self.lines
                        .push(format!("{pad}[{pos:04X}] LEAF 0x{:08X}", self.byte(pos + 1)));
                    pos += 2;
                }
                0x51 => {
                    let ii = (self.byte(pos + 1) << 8) | self.byte(pos + 2);
                    self.lines.push(format!("{pad}[{pos:04X}] LEAF 0x{ii:08X}"));
                    pos += 3;
                }
                0x52 => {
                    let ii = (self.byte(pos + 1) << 16) | (self.byte(pos + 2) << 8) | self.byte(pos + 3);
                    self.lines.push(format!("{pad}[{pos:04X}] LEAF 0x{ii:08X}"));
                    pos += 4;
                }
                _ => {
                    self.lines.push(format!("{pad}[{pos:04X}] UNKNOWN 0x{op:02X}"));
                    pos += 1;
                }
            }
        }
    }
}

/// Disassemble MOPP bytecode into indented tree lines; `origin` adds world-space annotations.
pub fn disassemble_mopp(mopp_bytes: &[u8], origin: Option<[f64; 3]>) -> Vec<String> {
    if mopp_bytes.is_empty() {
        return Vec::new();
    }
    let mut disassembler = Disassembler {
        data: mopp_bytes,
        origin,
        largest_dim: origin.and_then(|o| derive_largest_dim(mopp_bytes, o)),
        lines: Vec::new(),
    };
    disassembler.walk(0, mopp_bytes.len(), 0);
    disassembler.lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disassemble_round_trip_finds_one_leaf_per_triangle() {
        let t = (1.0 + 5f64.sqrt()) / 2.0;
        let verts = [
            [-1.0, t, 0.0], [1.0, t, 0.0], [-1.0, -t, 0.0], [1.0, -t, 0.0],
            [0.0, -1.0, t], [0.0, 1.0, t], [0.0, -1.0, -t], [0.0, 1.0, -t],
            [t, 0.0, -1.0], [t, 0.0, 1.0], [-t, 0.0, -1.0], [-t, 0.0, 1.0],
        ];
        let triangles = [
            [0, 11, 5], [0, 5, 1], [0, 1, 7], [0, 7, 10], [0, 10, 11],
            [1, 5, 9], [5, 11, 4], [11, 10, 2], [10, 7, 6], [7, 1, 8],
            [3, 9, 4], [3, 4, 2], [3, 2, 6], [3, 6, 8], [3, 8, 9],
            [4, 9, 5], [2, 4, 11], [6, 2, 10], [8, 6, 7], [9, 8, 1],
        ];
        let (bytes, origin, _) = compile_mopp(&verts, &triangles, 0.005, None);
        let lines = disassemble_mopp(&bytes, Some(origin));
        assert!(lines.iter().any(|l| l.contains("FILTER")));
        assert_eq!(lines.iter().filter(|l| l.contains("LEAF")).count(), 20);
    }

    #[test]
    fn output_ids_use_multi_byte_leaf_opcodes() {
        let verts = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let tri = [[0, 1, 2]];
        let tail = |id: u32, n: usize| {
            let (bytes, _, _) = compile_mopp(&verts, &tri, 0.005, Some(&[id]));
            bytes[bytes.len() - n..].to_vec()
        };
        assert_eq!(tail(5, 1), vec![0x35]);
        assert_eq!(tail(0x100, 3), vec![0x51, 0x01, 0x00]);
        assert_eq!(tail(0x20, 2), vec![0x50, 0x20]);
    }
}
