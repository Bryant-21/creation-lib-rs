// Layout of the hknpShapeMassProperties block (0x30 bytes):
//   +0x00..0x10   hkReferencedObject parent (16 bytes, all zeros)
//   +0x10..0x18   centerOfMass: hkInt16[4]   (hkPackedVector3, 8 bytes)
//   +0x18..0x20   inertia:      hkInt16[4]   (hkPackedVector3, 8 bytes)
//   +0x20..0x28   majorAxisSpace: hkInt16[4] (hkPackedUnitVector<4>, 8 bytes)
//   +0x28..0x2C   mass:   hkReal (f32)
//   +0x2C..0x30   volume: hkReal (f32)

#[derive(Debug, Clone, PartialEq)]
pub struct MassProperties {
    pub mass: f32,
    pub volume: f32,
    /// Inverse-mass; 0.0 for static bodies (mass <= 0).
    pub inverse_mass: f32,
    /// Inverse inertia tensor diagonal, in major-axis space.
    pub inverse_inertia_diag: [f32; 3],
    /// Shape-local space.
    pub center_of_mass: [f32; 3],
    /// Quaternion (x, y, z, w) rotating from inertia major-axis-space to shape space.
    pub major_axis_space: [f32; 4],
}

impl MassProperties {
    pub fn zero() -> Self {
        MassProperties {
            mass: 0.0,
            volume: 0.0,
            inverse_mass: 0.0,
            inverse_inertia_diag: [0.0; 3],
            center_of_mass: [0.0; 3],
            major_axis_space: [0.0, 0.0, 0.0, 1.0],
        }
    }
}

/// Real mass distribution decoded from a FO76 source body's `hknpRefMassDistribution`, in Havok units and shape-local
/// space. It replaces the AABB box approximation in [`polytope_mass_properties`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SourceMassDistribution {
    pub center_of_mass: [f32; 3],
    /// Shape volume (Havok units³). FO4 clutter is density 1.0, so mass == volume.
    pub volume: f32,
    /// Diagonalized inertia tensor for unit mass (multiply by mass for forward inertia).
    pub unit_inertia: [f32; 3],
    /// Quaternion (x,y,z,w): rotation from inertia major-axis space to shape space.
    pub major_axis_space: [f32; 4],
}

/// Builds [`MassProperties`] from a FO76 source mass distribution at density 1.0 (mass == volume). COM, volume and
/// majorAxisSpace are carried verbatim; zeroed (static) when the source volume is non-positive or non-finite.
pub fn mass_properties_from_source(dist: &SourceMassDistribution) -> MassProperties {
    let mass = dist.volume;
    if mass <= 0.0 || !mass.is_finite() {
        return MassProperties::zero();
    }
    diagonalized_mass_properties(
        mass,
        dist.volume,
        dist.unit_inertia.map(|inertia| inertia * mass),
        dist.center_of_mass,
        dist.major_axis_space,
    )
}

fn diagonalized_mass_properties(
    mass: f32,
    volume: f32,
    forward: [f32; 3],
    center: [f32; 3],
    q: [f32; 4],
) -> MassProperties {
    let inv = |i: f32| {
        if i > 0.0 && i.is_finite() {
            1.0 / i
        } else {
            0.0
        }
    };
    let com = if center.iter().all(|c| c.is_finite()) {
        center
    } else {
        [0.0; 3]
    };
    let n = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    let major_axis_space = if n > 1e-6 && n.is_finite() {
        [q[0] / n, q[1] / n, q[2] / n, q[3] / n]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    };
    MassProperties {
        mass,
        volume,
        inverse_mass: 1.0 / mass,
        inverse_inertia_diag: [inv(forward[0]), inv(forward[1]), inv(forward[2])],
        center_of_mass: com,
        major_axis_space,
    }
}

/// The centroid of convex pieces' union, as one solid (fitted pieces overlap, and summing them counts the overlap
/// twice), sampled at the centres of a grid of cubes. `None` when they enclose no volume.
pub fn hull_centre(pieces: &[Vec<[f32; 3]>]) -> Option<[f32; 3]> {
    const CELLS: f32 = 128.0; // along the longest side
    let planes: Vec<Vec<[f32; 4]>> =
        pieces.iter().filter_map(|piece| super::hull::compute_hull_topology_robust(piece).ok()).map(|hull| hull.planes).collect();
    let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
    for v in pieces.iter().flatten() {
        for i in 0..3 {
            lo[i] = lo[i].min(v[i]);
            hi[i] = hi[i].max(v[i]);
        }
    }
    let side: [f32; 3] = std::array::from_fn(|i| hi[i] - lo[i]);
    let cell = side.iter().fold(0.0f32, |a, &b| a.max(b)) / CELLS;
    if !(cell > 0.0) {
        return None;
    }
    let n = side.map(|s| (s / cell).ceil().max(1.0) as usize);
    // The grid is centred on the AABB, so a symmetric solid's centre comes out on its middle.
    let start: [f32; 3] = std::array::from_fn(|i| lo[i] + (side[i] - n[i] as f32 * cell) / 2.0 + cell / 2.0);
    let (mut count, mut moment) = (0u64, [0.0f64; 3]);
    for x in 0..n[0] {
        for y in 0..n[1] {
            for z in 0..n[2] {
                let p = [start[0] + x as f32 * cell, start[1] + y as f32 * cell, start[2] + z as f32 * cell];
                let within = |hull: &Vec<[f32; 4]>| hull.iter().all(|q| q[0] * p[0] + q[1] * p[1] + q[2] * p[2] + q[3] <= 0.0);
                if planes.iter().any(within) {
                    count += 1;
                    for i in 0..3 {
                        moment[i] += f64::from(p[i]);
                    }
                }
            }
        }
    }
    if count == 0 {
        return None;
    }
    Some(moment.map(|m| (m / count as f64) as f32))
}

/// AABB-approximated mass properties for a convex polytope: COM at the AABB centroid, box inertia
/// `I_x = (1/12) * mass * (extents_y^2 + extents_z^2)` (and cyclic), identity major axes. Zeroed (static) for mass <=
/// 0.
pub fn polytope_mass_properties(verts: &[[f32; 3]], mass: f32) -> MassProperties {
    if mass <= 0.0 || verts.is_empty() {
        return MassProperties::zero();
    }
    let (mn, mx) = verts.iter().fold(
        ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]),
        |(mn, mx), v| {
            (
                [mn[0].min(v[0]), mn[1].min(v[1]), mn[2].min(v[2])],
                [mx[0].max(v[0]), mx[1].max(v[1]), mx[2].max(v[2])],
            )
        },
    );
    let extents = [mx[0] - mn[0], mx[1] - mn[1], mx[2] - mn[2]];
    let center = [
        (mn[0] + mx[0]) * 0.5,
        (mn[1] + mx[1]) * 0.5,
        (mn[2] + mx[2]) * 0.5,
    ];
    let m12 = mass / 12.0;
    let ix = m12 * (extents[1] * extents[1] + extents[2] * extents[2]);
    let iy = m12 * (extents[0] * extents[0] + extents[2] * extents[2]);
    let iz = m12 * (extents[0] * extents[0] + extents[1] * extents[1]);
    let volume = extents[0] * extents[1] * extents[2];
    MassProperties {
        mass,
        volume,
        inverse_mass: 1.0 / mass,
        inverse_inertia_diag: [
            if ix > 0.0 { 1.0 / ix } else { 0.0 },
            if iy > 0.0 { 1.0 / iy } else { 0.0 },
            if iz > 0.0 { 1.0 / iz } else { 0.0 },
        ],
        center_of_mass: center,
        major_axis_space: [0.0, 0.0, 0.0, 1.0],
    }
}

/// AABB-approximated mass properties for a triangle mesh; same as `polytope_mass_properties`, `_tris` is unused.
pub fn mesh_mass_properties(verts: &[[f32; 3]], _tris: &[[u32; 3]], mass: f32) -> MassProperties {
    polytope_mass_properties(verts, mass)
}

/// Compound mass properties from the union AABB of all children and the total mass (per-child masses are ignored),
/// adequate for the static and kinematic bodies that dominate vanilla content.
pub fn compound_mass_properties(
    children: &[(&[[f32; 3]], f32)],
    total_mass: f32,
) -> MassProperties {
    if total_mass <= 0.0 || children.is_empty() {
        return MassProperties::zero();
    }
    let mut mn = [f32::INFINITY; 3];
    let mut mx = [f32::NEG_INFINITY; 3];
    let mut have_any = false;
    for (verts, _) in children {
        for v in *verts {
            mn[0] = mn[0].min(v[0]);
            mn[1] = mn[1].min(v[1]);
            mn[2] = mn[2].min(v[2]);
            mx[0] = mx[0].max(v[0]);
            mx[1] = mx[1].max(v[1]);
            mx[2] = mx[2].max(v[2]);
            have_any = true;
        }
    }
    if !have_any {
        return MassProperties::zero();
    }
    let extents = [mx[0] - mn[0], mx[1] - mn[1], mx[2] - mn[2]];
    let center = [
        (mn[0] + mx[0]) * 0.5,
        (mn[1] + mx[1]) * 0.5,
        (mn[2] + mx[2]) * 0.5,
    ];
    let m12 = total_mass / 12.0;
    let ix = m12 * (extents[1] * extents[1] + extents[2] * extents[2]);
    let iy = m12 * (extents[0] * extents[0] + extents[2] * extents[2]);
    let iz = m12 * (extents[0] * extents[0] + extents[1] * extents[1]);
    let volume = extents[0] * extents[1] * extents[2];
    MassProperties {
        mass: total_mass,
        volume,
        inverse_mass: 1.0 / total_mass,
        inverse_inertia_diag: [
            if ix > 0.0 { 1.0 / ix } else { 0.0 },
            if iy > 0.0 { 1.0 / iy } else { 0.0 },
            if iz > 0.0 { 1.0 / iz } else { 0.0 },
        ],
        center_of_mass: center,
        major_axis_space: [0.0, 0.0, 0.0, 1.0],
    }
}

/// Diagonalizes a symmetric 3x3 inertia tensor (row-major) with Jacobi rotations. Returns `(eigenvalues,
/// quaternion_xyzw)`; the quaternion rotates from major-axis space into the body frame. Diagonal input yields the
/// identity quaternion.
pub fn diagonalize_inertia(inertia_3x3: [f32; 9]) -> ([f32; 3], [f32; 4]) {
    let mut a: [[f64; 3]; 3] = [
        [
            inertia_3x3[0] as f64,
            inertia_3x3[1] as f64,
            inertia_3x3[2] as f64,
        ],
        [
            inertia_3x3[3] as f64,
            inertia_3x3[4] as f64,
            inertia_3x3[5] as f64,
        ],
        [
            inertia_3x3[6] as f64,
            inertia_3x3[7] as f64,
            inertia_3x3[8] as f64,
        ],
    ];
    let mut v: [[f64; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

    const MAX_SWEEPS: usize = 50;
    const EPS: f64 = 1e-12;

    for _ in 0..MAX_SWEEPS {
        let off = a[0][1].abs() + a[0][2].abs() + a[1][2].abs();
        if off < EPS {
            break;
        }
        for p in 0..2 {
            for q in (p + 1)..3 {
                let apq = a[p][q];
                if apq.abs() < EPS {
                    continue;
                }
                let app = a[p][p];
                let aqq = a[q][q];
                let theta = (aqq - app) / (2.0 * apq);
                let t = if theta.abs() > 1e15 {
                    1.0 / (2.0 * theta)
                } else {
                    let sign = if theta >= 0.0 { 1.0 } else { -1.0 };
                    sign / (theta.abs() + (theta * theta + 1.0).sqrt())
                };
                let c = 1.0 / (t * t + 1.0).sqrt();
                let s = t * c;

                a[p][p] = app - t * apq;
                a[q][q] = aqq + t * apq;
                a[p][q] = 0.0;
                a[q][p] = 0.0;
                for i in 0..3 {
                    if i != p && i != q {
                        let aip = a[i][p];
                        let aiq = a[i][q];
                        a[i][p] = c * aip - s * aiq;
                        a[i][q] = s * aip + c * aiq;
                        a[p][i] = a[i][p];
                        a[q][i] = a[i][q];
                    }
                }
                for i in 0..3 {
                    let vip = v[i][p];
                    let viq = v[i][q];
                    v[i][p] = c * vip - s * viq;
                    v[i][q] = s * vip + c * viq;
                }
            }
        }
    }

    let det = v[0][0] * (v[1][1] * v[2][2] - v[1][2] * v[2][1])
        - v[0][1] * (v[1][0] * v[2][2] - v[1][2] * v[2][0])
        + v[0][2] * (v[1][0] * v[2][1] - v[1][1] * v[2][0]);
    if det < 0.0 {
        for i in 0..3 {
            v[i][0] = -v[i][0];
        }
    }

    let trace = v[0][0] + v[1][1] + v[2][2];
    let (qx, qy, qz, qw) = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        let qw = 0.25 * s;
        let qx = (v[2][1] - v[1][2]) / s;
        let qy = (v[0][2] - v[2][0]) / s;
        let qz = (v[1][0] - v[0][1]) / s;
        (qx, qy, qz, qw)
    } else if v[0][0] > v[1][1] && v[0][0] > v[2][2] {
        let s = (1.0 + v[0][0] - v[1][1] - v[2][2]).sqrt() * 2.0;
        let qx = 0.25 * s;
        let qy = (v[0][1] + v[1][0]) / s;
        let qz = (v[0][2] + v[2][0]) / s;
        let qw = (v[2][1] - v[1][2]) / s;
        (qx, qy, qz, qw)
    } else if v[1][1] > v[2][2] {
        let s = (1.0 + v[1][1] - v[0][0] - v[2][2]).sqrt() * 2.0;
        let qx = (v[0][1] + v[1][0]) / s;
        let qy = 0.25 * s;
        let qz = (v[1][2] + v[2][1]) / s;
        let qw = (v[0][2] - v[2][0]) / s;
        (qx, qy, qz, qw)
    } else {
        let s = (1.0 + v[2][2] - v[0][0] - v[1][1]).sqrt() * 2.0;
        let qx = (v[0][2] + v[2][0]) / s;
        let qy = (v[1][2] + v[2][1]) / s;
        let qz = 0.25 * s;
        let qw = (v[1][0] - v[0][1]) / s;
        (qx, qy, qz, qw)
    };
    let n = (qx * qx + qy * qy + qz * qz + qw * qw).sqrt();
    let (qx, qy, qz, qw) = if n > 1e-12 {
        (qx / n, qy / n, qz / n, qw / n)
    } else {
        (0.0, 0.0, 0.0, 1.0)
    };

    (
        [a[0][0] as f32, a[1][1] as f32, a[2][2] as f32],
        [qx as f32, qy as f32, qz as f32, qw as f32],
    )
}

/// Packs three f32 components into the 8-byte hkPackedVector3: three signed 16-bit mantissas plus a shared scale word
/// `m3` (the high 16 bits of an f32); each component decodes as `mantissa_i * 65536 * bitcast_f32(m3 << 16)`. `m3` must
/// be a real float scale, not a raw power-of-2 exponent: a tiny `m3` decodes to a denormal, inertia collapses to ~0 and
/// `inverseInertia` becomes +Inf, then NaN. Vanilla scale words are ~10752 (0x2A00).
pub fn pack_vector3(v: [f32; 3]) -> [u8; 8] {
    let max_abs = v[0].abs().max(v[1].abs()).max(v[2].abs());
    let mut out = [0u8; 8];
    if max_abs == 0.0 || !max_abs.is_finite() {
        // An all-zero packed vector decodes to zero. This covers NaN/Inf and static bodies (inverse-of-zero inertia),
        // as vanilla writes for mass=0 shapes.
        return out;
    }
    // Pick the scale word m3 so every component fits in i16: |v_i / S| <= 32767 with S = 65536 * bf and
    // bf = bitcast_f32(m3 << 16). The smallest usable bf is max_abs / (32767 * 65536), rounded up to the next
    // representable high-16-bit float so the largest mantissa never overflows.
    let bf_min = max_abs / (32767.0 * 65536.0);
    let mut bits = bf_min.to_bits();
    if bits & 0x0000_FFFF != 0 {
        bits = (bits & 0xFFFF_0000).wrapping_add(0x0001_0000);
    }
    let m3 = (bits >> 16) as u16;
    let scale = 65536.0_f32 * f32::from_bits((m3 as u32) << 16);
    let to_i16 = |x: f32| -> i16 {
        let q = (x / scale).round();
        if q >= 32767.0 {
            32767
        } else if q <= -32768.0 {
            -32768
        } else {
            q as i16
        }
    };
    out[0..2].copy_from_slice(&to_i16(v[0]).to_le_bytes());
    out[2..4].copy_from_slice(&to_i16(v[1]).to_le_bytes());
    out[4..6].copy_from_slice(&to_i16(v[2]).to_le_bytes());
    out[6..8].copy_from_slice(&m3.to_le_bytes());
    out
}

pub fn unpack_vector3(bytes: &[u8; 8]) -> [f32; 3] {
    let m0 = i16::from_le_bytes([bytes[0], bytes[1]]) as f32;
    let m1 = i16::from_le_bytes([bytes[2], bytes[3]]) as f32;
    let m2 = i16::from_le_bytes([bytes[4], bytes[5]]) as f32;
    let m3 = u16::from_le_bytes([bytes[6], bytes[7]]);
    let scale = 65536.0_f32 * f32::from_bits((m3 as u32) << 16);
    [m0 * scale, m1 * scale, m2 * scale]
}

/// Packs a unit quaternion `(x, y, z, w)` into hkPackedUnitVector<4>: `stored_u16 = trunc(q * 30000) + 32768` per
/// component (vanilla's identity majorAxisSpace is `[-32768,-32768,-32768,-2768]` as i16). The engine normalizes after
/// unpack, so only the `+32768` offset must be exact; a 16384/16384 offset/scale gives a non-unit rotation and a NaN
/// inertia tensor.
pub fn pack_unit_quat(q: [f32; 4]) -> [u8; 8] {
    let pack_one = |x: f32| -> u16 { ((x * 30000.0) as i32 + 32768).clamp(0, 65535) as u16 };
    let m0 = pack_one(q[0]);
    let m1 = pack_one(q[1]);
    let m2 = pack_one(q[2]);
    let m3 = pack_one(q[3]);
    let mut out = [0u8; 8];
    out[0..2].copy_from_slice(&m0.to_le_bytes());
    out[2..4].copy_from_slice(&m1.to_le_bytes());
    out[4..6].copy_from_slice(&m2.to_le_bytes());
    out[6..8].copy_from_slice(&m3.to_le_bytes());
    out
}

pub fn unpack_unit_quat(bytes: &[u8; 8]) -> [f32; 4] {
    let unp = |off: usize| -> f32 {
        let m = u16::from_le_bytes([bytes[off], bytes[off + 1]]) as i32;
        (m - 32768) as f32 / 30000.0
    };
    [unp(0), unp(2), unp(4), unp(6)]
}

/// Decompresses a 0x30-byte `hknpShapeMassProperties` block into `Some((mass, forward_inertia, com_local,
/// major_axis_space))`: the forward (not inverse) principal inertia from `+0x18` (the caller inverts per axis), the
/// shape-local COM from `+0x10` and the unit quaternion (x,y,z,w) from `+0x20`. `None` when the mass at `+0x28` is
/// non-positive or non-finite.
pub fn decompress_mass_properties_block(
    bytes: &[u8; 0x30],
) -> Option<(f32, [f32; 3], [f32; 3], [f32; 4])> {
    let mass = f32::from_le_bytes(bytes[0x28..0x2C].try_into().unwrap());
    if !(mass > 0.0 && mass.is_finite()) {
        return None;
    }
    let com = unpack_vector3(bytes[0x10..0x18].try_into().unwrap());
    let forward_inertia = unpack_vector3(bytes[0x18..0x20].try_into().unwrap());
    let major_axis_space = unpack_unit_quat(bytes[0x20..0x28].try_into().unwrap());
    Some((mass, forward_inertia, com, major_axis_space))
}

pub fn serialize_mass_properties_block(mp: &MassProperties) -> [u8; 0x30] {
    let mut out = [0u8; 0x30];
    out[0x10..0x18].copy_from_slice(&pack_vector3(mp.center_of_mass));
    // +0x18..0x20: inertia (hkPackedVector3). hkCompressedMassProperties stores the forward principal inertia (the
    // engine inverts it), but we hold the inverse diagonal, so convert back. A zero inverse (static body) maps to
    // forward 0, as in vanilla statics.
    let forward_inertia = [
        if mp.inverse_inertia_diag[0] > 0.0 {
            1.0 / mp.inverse_inertia_diag[0]
        } else {
            0.0
        },
        if mp.inverse_inertia_diag[1] > 0.0 {
            1.0 / mp.inverse_inertia_diag[1]
        } else {
            0.0
        },
        if mp.inverse_inertia_diag[2] > 0.0 {
            1.0 / mp.inverse_inertia_diag[2]
        } else {
            0.0
        },
    ];
    out[0x18..0x20].copy_from_slice(&pack_vector3(forward_inertia));
    out[0x20..0x28].copy_from_slice(&pack_unit_quat(mp.major_axis_space));
    out[0x28..0x2C].copy_from_slice(&mp.mass.to_le_bytes());
    out[0x2C..0x30].copy_from_slice(&mp.volume.to_le_bytes());
    out
}

/// Compressed mass-properties block decoded verbatim from a source `hknpShapeMassProperties`; the int16 words are
/// already packed with the hkPackedVector primitives, so they carry through without an unpack/repack round trip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompressedMassProperties {
    pub center_of_mass: [i16; 4],
    pub inertia: [i16; 4],
    pub major_axis_space: [i16; 4],
    pub mass: f32,
    pub volume: f32,
}

impl CompressedMassProperties {
    /// Rebase a movable FO76 hull to FO4 unit density in the hull's original principal frame.
    pub fn at_unit_density(&self) -> Option<Self> {
        let bytes = serialize_compressed_mass_properties_block(self);
        let (mass, forward, center, rotation) = decompress_mass_properties_block(&bytes)?;
        let valid_inertia = |v: f32| v.is_finite() && v > 0.0;
        let norm_squared = rotation.iter().map(|v| v * v).sum::<f32>();
        if !self.volume.is_finite()
            || self.volume <= 0.0
            || !center.into_iter().all(f32::is_finite)
            || (norm_squared - 1.0).abs() >= 0.01
            || !forward.into_iter().all(valid_inertia)
        {
            return None;
        }
        if mass == self.volume {
            return Some(*self);
        }
        let ratio = f64::from(self.volume) / f64::from(mass);
        let scaled = forward.map(|moment| (f64::from(moment) * ratio) as f32);
        if !scaled.into_iter().all(valid_inertia) {
            return None;
        }
        let packed = pack_vector3(scaled);
        if !unpack_vector3(&packed).into_iter().all(valid_inertia) {
            return None;
        }
        Some(Self {
            mass: self.volume,
            inertia: std::array::from_fn(|i| {
                i16::from_le_bytes([packed[2 * i], packed[2 * i + 1]])
            }),
            ..*self
        })
    }

    pub(super) fn unpack(&self) -> Option<MassProperties> {
        let bytes = serialize_compressed_mass_properties_block(self);
        let (mass, forward, center, rotation) = decompress_mass_properties_block(&bytes)?;
        if !forward.iter().all(|inertia| inertia.is_finite() && *inertia > 0.0) {
            return None;
        }
        Some(diagonalized_mass_properties(mass, self.volume, forward, center, rotation))
    }
}

pub fn serialize_compressed_mass_properties_block(props: &CompressedMassProperties) -> [u8; 0x30] {
    let mut out = [0u8; 0x30];
    for (i, v) in props.center_of_mass.iter().enumerate() {
        out[0x10 + i * 2..0x12 + i * 2].copy_from_slice(&v.to_le_bytes());
    }
    for (i, v) in props.inertia.iter().enumerate() {
        out[0x18 + i * 2..0x1A + i * 2].copy_from_slice(&v.to_le_bytes());
    }
    for (i, v) in props.major_axis_space.iter().enumerate() {
        out[0x20 + i * 2..0x22 + i * 2].copy_from_slice(&v.to_le_bytes());
    }
    out[0x28..0x2C].copy_from_slice(&props.mass.to_le_bytes());
    out[0x2C..0x30].copy_from_slice(&props.volume.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cuboid(lo: [f32; 3], hi: [f32; 3]) -> Vec<[f32; 3]> {
        (0..8).map(|i: usize| std::array::from_fn(|k| if i >> k & 1 == 0 { lo[k] } else { hi[k] })).collect()
    }

    #[test]
    fn hull_centre_is_the_centroid_of_the_pieces_union() {
        // A unit cube given twice and a box of twice its volume beside it: one solid 3 long, its middle at x 1.5
        // (summing the pieces would count the cube twice and put it at 1.25).
        let cube = cuboid([0.0; 3], [1.0; 3]);
        let joined = hull_centre(&[cube.clone(), cube, cuboid([1.0, 0.0, 0.0], [3.0, 1.0, 1.0])]).unwrap();
        for (got, want) in joined.iter().zip([1.5, 0.5, 0.5]) {
            assert!((got - want).abs() < 0.02, "{joined:?}");
        }
    }

    #[test]
    fn unit_density_preserves_child_frame_and_scales_its_authored_inertia() {
        // A convex child whose FO4 counterpart has the same volume and packed inertia [27140, 516, 26780, 10112].
        let source = CompressedMassProperties {
            center_of_mass: [-5026, 22323, -4651, 8576],
            inertia: [26504, 504, 26152, 11392],
            major_axis_space: [-32768, -32768, -32768, -2768],
            mass: 0.35838038,
            volume: 0.00035838038,
        };
        let moments = |props: &CompressedMassProperties| {
            decompress_mass_properties_block(&serialize_compressed_mass_properties_block(props))
                .unwrap()
                .1
        };
        let source_moments = moments(&source);
        let native_moments = moments(&CompressedMassProperties {
            mass: source.volume,
            inertia: [27140, 516, 26780, 10112],
            ..source
        });
        let target = source.at_unit_density().unwrap();
        assert_eq!(target.mass, source.volume);
        assert_eq!(target.center_of_mass, source.center_of_mass);
        assert_eq!(target.major_axis_space, source.major_axis_space);
        assert_eq!(target.at_unit_density(), Some(target));
        let half_mass = CompressedMassProperties { mass: source.mass * 0.5, ..source };
        let perturbed = half_mass.at_unit_density().unwrap();
        let perturbed_moments = moments(&perturbed);
        for (i, value) in moments(&target).into_iter().enumerate() {
            let expected = source_moments[i] * source.volume / source.mass;
            assert!((value / expected - 1.0).abs() < 0.001);
            assert!((value / native_moments[i] - 1.0).abs() < 0.001);
            assert!((perturbed_moments[i] / value - 2.0).abs() < 0.001);
        }
        for invalid in [
            CompressedMassProperties { mass: 0.0, ..source },
            CompressedMassProperties { volume: f32::INFINITY, ..source },
            CompressedMassProperties { inertia: [0; 4], ..source },
        ] {
            assert!(invalid.at_unit_density().is_none());
        }
    }

    #[test]
    fn packed_vector_and_quat_round_trip() {
        for v in [
            [0.0, 0.0, 0.0],
            [1.0, 2.0, 3.0],
            [-1.5, 0.5, -0.25],
            [100.0, -200.0, 300.0],
            [1e-3, 1e-4, 1e-5],
        ] {
            let unpacked = unpack_vector3(&pack_vector3(v));
            for i in 0..3 {
                // Shared exponent: small components relative to the dominant one lose precision, so allow 2%.
                let rel_err = (v[i] - unpacked[i]).abs() / v[i].abs().max(1e-6);
                assert!(rel_err < 2e-2, "v={v:?} got {unpacked:?}");
            }
        }

        // Vanilla inertia mantissas [13200, 21797, 14798] with scale word 10752 decode to ~1e-4; a raw power-of-2
        // exponent scheme gives ~1e-37 and +Inf inverse inertia.
        let mut vanilla = [0u8; 8];
        vanilla[0..2].copy_from_slice(&13200i16.to_le_bytes());
        vanilla[2..4].copy_from_slice(&21797i16.to_le_bytes());
        vanilla[4..6].copy_from_slice(&14798i16.to_le_bytes());
        vanilla[6..8].copy_from_slice(&10752u16.to_le_bytes());
        for c in unpack_vector3(&vanilla) {
            assert!(c > 1e-6 && c < 1e-2, "vanilla inertia decoded to {c}");
        }
        let want = [9.8e-5_f32, 1.6e-4, 1.1e-4];
        let packed = pack_vector3(want);
        let scale_word = u16::from_le_bytes([packed[6], packed[7]]);
        assert!(
            scale_word > 4096,
            "scale word must be a float scale, got {scale_word}"
        );
        let back = unpack_vector3(&packed);
        for i in 0..3 {
            assert!((back[i] - want[i]).abs() / want[i] < 0.02);
        }

        let identity = pack_unit_quat([0.0, 0.0, 0.0, 1.0]);
        let words: Vec<i16> = identity
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(
            words,
            vec![-32768, -32768, -32768, -2768],
            "vanilla majorAxisSpace"
        );
        for q in [[0.0_f32, 0.0, 0.0, 1.0], [0.5, -0.5, 0.5, 0.5]] {
            let unpacked = unpack_unit_quat(&pack_unit_quat(q));
            for i in 0..4 {
                assert!((q[i] - unpacked[i]).abs() < 1e-3);
            }
        }
    }

    #[test]
    fn mass_properties_from_source_distribution() {
        let dist = SourceMassDistribution {
            center_of_mass: [0.1, 0.2, -0.3],
            volume: 0.5,
            unit_inertia: [2.0, 4.0, 8.0],
            major_axis_space: [0.0, 0.0, 0.0, 1.0],
        };
        let mp = mass_properties_from_source(&dist);
        assert!((mp.mass - 0.5).abs() < 1e-6);
        assert!((mp.volume - 0.5).abs() < 1e-6);
        assert!((mp.inverse_mass - 2.0).abs() < 1e-6);
        assert_eq!(mp.center_of_mass, [0.1, 0.2, -0.3]);
        for (i, want) in [1.0, 0.5, 0.25].into_iter().enumerate() {
            assert!((mp.inverse_inertia_diag[i] - want).abs() < 1e-5);
        }
        let block = serialize_mass_properties_block(&mp);
        let com = unpack_vector3(block[0x10..0x18].try_into().unwrap());
        let inertia = unpack_vector3(block[0x18..0x20].try_into().unwrap());
        for (i, fwd) in [1.0, 2.0, 4.0].into_iter().enumerate() {
            assert!((com[i] - dist.center_of_mass[i]).abs() < 1e-3);
            assert!((inertia[i] - fwd).abs() / fwd < 0.02);
        }

        let zero_volume = mass_properties_from_source(&SourceMassDistribution {
            volume: 0.0,
            ..dist
        });
        assert_eq!(zero_volume.inverse_mass, 0.0);
        assert_eq!(zero_volume.inverse_inertia_diag, [0.0; 3]);
    }

    fn quat_norm(q: [f32; 4]) -> f32 {
        (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt()
    }

    fn quat_to_rot(q: [f32; 4]) -> [[f32; 3]; 3] {
        let (x, y, z, w) = (q[0], q[1], q[2], q[3]);
        [
            [
                1.0 - 2.0 * (y * y + z * z),
                2.0 * (x * y - z * w),
                2.0 * (x * z + y * w),
            ],
            [
                2.0 * (x * y + z * w),
                1.0 - 2.0 * (x * x + z * z),
                2.0 * (y * z - x * w),
            ],
            [
                2.0 * (x * z - y * w),
                2.0 * (y * z + x * w),
                1.0 - 2.0 * (x * x + y * y),
            ],
        ]
    }

    fn matmul3(a: [[f32; 3]; 3], b: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
        std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
    }

    fn transpose3(a: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
        std::array::from_fn(|i| std::array::from_fn(|j| a[j][i]))
    }

    #[test]
    fn diagonalize_inertia_recovers_principal_axes() {
        let sorted = |mut eigs: [f32; 3]| {
            eigs.sort_by(|a, b| a.partial_cmp(b).unwrap());
            eigs
        };
        let (eigs, q) = diagonalize_inertia([0.0; 9]);
        assert_eq!(eigs, [0.0; 3]);
        assert!((quat_norm(q) - 1.0).abs() < 1e-5);

        let (eigs, q) = diagonalize_inertia([5.0, 0.0, 0.0, 0.0, 7.0, 0.0, 0.0, 0.0, 9.0]);
        for (got, want) in sorted(eigs).into_iter().zip([5.0, 7.0, 9.0]) {
            assert!((got - want).abs() < 1e-4);
        }
        assert!((quat_norm(q) - 1.0).abs() < 1e-5);

        // diag(2, 5, 8) rotated 30 degrees about Z.
        let (s, c) = std::f32::consts::FRAC_PI_6.sin_cos();
        let rot = [[c, -s, 0.0], [s, c, 0.0], [0.0, 0.0, 1.0]];
        let diag = [[2.0_f32, 0.0, 0.0], [0.0, 5.0, 0.0], [0.0, 0.0, 8.0]];
        let i_full = matmul3(matmul3(rot, diag), transpose3(rot));
        let (eigs, q) = diagonalize_inertia(std::array::from_fn(|k| i_full[k / 3][k % 3]));
        assert!((quat_norm(q) - 1.0).abs() < 1e-4);
        for (got, want) in sorted(eigs).into_iter().zip([2.0, 5.0, 8.0]) {
            assert!((got - want).abs() < 1e-3, "eig {got} vs {want}");
        }
        let r = quat_to_rot(q);
        let i_rot = matmul3(matmul3(transpose3(r), i_full), r);
        let off = i_rot[0][1].abs() + i_rot[0][2].abs() + i_rot[1][2].abs();
        assert!(off < 1e-3, "off-diagonals {off} in {i_rot:?}");
    }
}
