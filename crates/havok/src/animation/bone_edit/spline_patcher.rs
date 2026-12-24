//! Unmodified tracks stay byte-verbatim; modified tracks are decoded, offset and re-quantized.
//! Math is f64 throughout and `round` is half-to-even like Python's.

use std::f64::consts::PI;

use super::{Quat, Vec3, find_object_mut, int_array, quat_multiply, quat_normalize};
use crate::hkx::HkxFile;
use crate::hkx::types::HkxValue;

type Res<T> = Result<T, String>;

pub const QT_8BIT: u8 = 0;
pub const ROTQT_32BIT: u8 = 2;
pub const ROTQT_40BIT: u8 = 3;
pub const ROTQT_48BIT: u8 = 4;
pub const ROTQT_THREECOMP16: u8 = 5;
pub const ROTQT_UNCOMPRESSED: u8 = 6;

const STATIC_X: u8 = 1;
const SPLINE_X: u8 = 16;

fn rot_size(rot_quant: u8) -> usize {
    match rot_quant {
        ROTQT_40BIT => 5,
        ROTQT_48BIT => 6,
        ROTQT_THREECOMP16 => 8,
        ROTQT_UNCOMPRESSED => 16,
        _ => 4,
    }
}

fn rot_alignment(rot_quant: u8) -> usize {
    match rot_quant {
        ROTQT_40BIT => 1,
        ROTQT_48BIT | ROTQT_THREECOMP16 => 2,
        _ => 4,
    }
}

fn align(pos: usize, alignment: usize) -> usize {
    (pos + alignment - 1) & !(alignment - 1)
}

fn scalar_size(quant: u8) -> usize {
    if quant == QT_8BIT { 1 } else { 2 }
}

fn count_bits(flags: u8, mask: u8) -> usize {
    (flags & mask).count_ones() as usize
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Identity,
    Static,
    Spline,
}

fn classify(flags: u8) -> TrackKind {
    if flags & 0xF0 != 0 {
        TrackKind::Spline
    } else if flags & 0x0F != 0 {
        TrackKind::Static
    } else {
        TrackKind::Identity
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackMask {
    pub pos_quant: u8,
    pub rot_quant: u8,
    pub scale_quant: u8,
    pub pos_type: TrackKind,
    pub rot_type: TrackKind,
    pub scale_type: TrackKind,
    pub pos_flags: u8,
    pub rot_flags: u8,
    pub scale_flags: u8,
}

pub fn parse_track_mask(b: [u8; 4]) -> TrackMask {
    TrackMask {
        pos_quant: b[0] & 0x3,
        rot_quant: ((b[0] >> 2) & 0xF) + 2,
        scale_quant: (b[0] >> 6) & 0x3,
        pos_type: classify(b[1]),
        rot_type: classify(b[2]),
        scale_type: classify(b[3]),
        pos_flags: b[1],
        rot_flags: b[2],
        scale_flags: b[3],
    }
}

fn read_u16(d: &[u8], p: usize) -> Res<u16> {
    d.get(p..p + 2).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or_else(|| "read out of range".into())
}

fn read_u32(d: &[u8], p: usize) -> Res<u32> {
    d.get(p..p + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok_or_else(|| "read out of range".into())
}

fn read_f32(d: &[u8], p: usize) -> Res<f32> {
    read_u32(d, p).map(f32::from_bits)
}

pub fn decode_scalar(data: &[u8], pos: usize, mn: f64, mx: f64, quant: u8) -> Res<f64> {
    if quant == QT_8BIT {
        let raw = *data.get(pos).ok_or("scalar read out of range")?;
        Ok(mn + (mx - mn) * (raw as f64 / 255.0))
    } else {
        let raw = read_u16(data, pos)?;
        Ok(mn + (mx - mn) * (raw as f64 / 65535.0))
    }
}

pub fn encode_scalar(val: f64, mn: f64, mx: f64, quant: u8) -> Vec<u8> {
    if (mx - mn).abs() < 1e-30 {
        return if quant == QT_8BIT { vec![0] } else { vec![0, 0] };
    }
    let t = (val - mn) / (mx - mn);
    if quant == QT_8BIT {
        vec![(t * 255.0).round_ties_even().clamp(0.0, 255.0) as u8]
    } else {
        ((t * 65535.0).round_ties_even().clamp(0.0, 65535.0) as u16).to_le_bytes().to_vec()
    }
}

fn smallest_three_result(a: f64, b: f64, c: f64, d: f64, which: u32) -> Quat {
    match which {
        0 => [d, a, b, c],
        1 => [a, d, b, c],
        2 => [a, b, d, c],
        _ => [a, b, c, d],
    }
}

/// CPython 3.12+ `sum()` of floats: Neumaier-compensated, not a plain running sum.
fn py_sum(values: &[f64]) -> f64 {
    let (mut total, mut comp) = (0.0f64, 0.0f64);
    for &x in values {
        let t = total + x;
        comp += if total.abs() >= x.abs() { (total - t) + x } else { (x - t) + total };
        total = t;
    }
    if comp != 0.0 && comp.is_finite() { total + comp } else { total }
}

fn normalize_if_nonzero(r: Quat) -> Quat {
    let n = py_sum(&r.map(|c| c * c)).sqrt();
    if n > 1e-10 { [r[0] / n, r[1] / n, r[2] / n, r[3] / n] } else { r }
}

fn w_from_vals(vals: [f64; 3]) -> f64 {
    (1.0 - py_sum(&vals.map(|v| v * v))).max(0.0).sqrt()
}

fn decode_quat_48bit(d: &[u8], pos: usize) -> Res<Quat> {
    const FRACTAL: f64 = 0.000043161;
    const MASK: u32 = (1 << 15) - 1;
    const HALF: i64 = (MASK >> 1) as i64;
    let (x, y, z) = (read_u16(d, pos)? as u32, read_u16(d, pos + 2)? as u32, read_u16(d, pos + 4)? as u32);
    let shift = ((y >> 14) & 2) | ((x >> 15) & 1);
    let f = |v: u32| ((v & MASK) as i64 - HALF) as f64 * FRACTAL;
    let vals = [f(x), f(y), f(z)];
    let w = w_from_vals(vals);
    let w = if (z >> 15) != 0 { -w } else { w };
    Ok(normalize_if_nonzero(smallest_three_result(vals[0], vals[1], vals[2], w, shift)))
}

/// First index of the largest magnitude (Python `list.index(max(..))`).
fn max_abs_index(q: &Quat) -> usize {
    let mut best = 0;
    for i in 1..4 {
        if q[i].abs() > q[best].abs() {
            best = i;
        }
    }
    best
}

fn rest_of(q: &Quat, skip: usize) -> [f64; 3] {
    let mut out = [0.0; 3];
    let mut k = 0;
    for (j, v) in q.iter().enumerate() {
        if j != skip {
            out[k] = *v;
            k += 1;
        }
    }
    out
}

fn encode_quat_48bit(q: Quat) -> Vec<u8> {
    const FRACTAL: f64 = 0.000043161;
    const MASK: i64 = (1 << 15) - 1;
    const HALF: f64 = (MASK >> 1) as f64;
    let shift = max_abs_index(&q);
    let raw = rest_of(&q, shift).map(|v| ((v / FRACTAL + HALF).round_ties_even() as i64).clamp(0, MASK) as u16);
    let mut x = raw[0] & MASK as u16;
    let mut y = raw[1] & MASK as u16;
    let mut z = raw[2] & MASK as u16;
    x |= ((shift & 1) as u16) << 15;
    y |= (((shift >> 1) & 1) as u16) << 15;
    if q[shift] < 0.0 {
        z |= 1 << 15;
    }
    [x.to_le_bytes(), y.to_le_bytes(), z.to_le_bytes()].concat()
}

fn decode_quat_40bit(d: &[u8], pos: usize) -> Res<Quat> {
    const FRACTAL: f64 = 0.000345436;
    let s = d.get(pos..pos + 5).ok_or("read out of range")?;
    let raw = s.iter().rev().fold(0u64, |acc, b| (acc << 8) | *b as u64);
    let f = |v: u64| (v as i64 - 2049) as f64 * FRACTAL;
    let vals = [f(raw & 0xFFF), f((raw >> 12) & 0xFFF), f((raw >> 24) & 0xFFF)];
    let w = w_from_vals(vals);
    let w = if (raw >> 38) & 1 != 0 { -w } else { w };
    let shift = ((raw >> 36) & 3) as u32;
    Ok(normalize_if_nonzero(smallest_three_result(vals[0], vals[1], vals[2], w, shift)))
}

fn encode_quat_40bit(q: Quat) -> Vec<u8> {
    const FRACTAL: f64 = 0.000345436;
    let shift = max_abs_index(&q);
    let raw = rest_of(&q, shift).map(|v| ((v / FRACTAL + 2049.0).round_ties_even() as i64).clamp(0, 0xFFF) as u64);
    let mut packed = raw[0] | (raw[1] << 12) | (raw[2] << 24);
    packed |= ((shift & 3) as u64) << 36;
    if q[shift] < 0.0 {
        packed |= 1 << 38;
    }
    packed.to_le_bytes()[..5].to_vec()
}

fn decode_quat_32bit(d: &[u8], pos: usize) -> Res<Quat> {
    let cval = read_u32(d, pos)?;
    let r_mask = (1u32 << 10) - 1;
    let r_frac = 1.0 / r_mask as f64;
    let r = ((cval >> 18) & r_mask) as f64 * r_frac;
    let r = 1.0 - r * r;

    let phi_theta = (cval & 0x3FFFF) as f64;
    let mut phi = phi_theta.sqrt().floor();
    let mut theta = 0.0;
    if phi > 0.0 {
        theta = (PI / 4.0) * (phi_theta - phi * phi) / phi;
        phi *= PI / 2.0 / 511.0;
    }
    let magnitude = (1.0 - r * r).max(0.0).sqrt();
    let (sp, cp) = (phi.sin(), phi.cos());
    let (st, ct) = (theta.sin(), theta.cos());
    let mut result = [sp * ct * magnitude, sp * st * magnitude, cp * magnitude, r];
    for (i, mask) in [0x1000_0000u32, 0x2000_0000, 0x4000_0000, 0x8000_0000].into_iter().enumerate() {
        if cval & mask != 0 {
            result[i] = -result[i];
        }
    }
    Ok(normalize_if_nonzero(result))
}

fn encode_quat_32bit(q: Quat) -> Vec<u8> {
    let mut signs = 0u32;
    let mut abs_vals = q.map(f64::abs);
    for i in 0..4 {
        if q[i] < 0.0 {
            signs |= 1 << (28 + i);
            abs_vals[i] = -q[i];
        }
    }
    let [x_a, y_a, z_a, w_a] = abs_vals;
    let r = w_a.clamp(0.0, 1.0);
    let r_mask = (1u32 << 10) - 1;
    let r_quant = (((1.0 - r).max(0.0).sqrt() * r_mask as f64).round_ties_even() as i64).min(r_mask as i64);

    let magnitude = (x_a * x_a + y_a * y_a + z_a * z_a).sqrt();
    let (phi, theta);
    if magnitude < 1e-10 {
        phi = 0.0;
        theta = 0.0;
    } else {
        phi = (z_a / magnitude).min(1.0).acos();
        let sin_phi = phi.sin();
        theta = if sin_phi < 1e-10 { 0.0 } else { (y_a / magnitude / sin_phi).atan2(x_a / magnitude / sin_phi) };
    }
    let phi_quant = ((phi * 511.0 / (PI / 2.0)).round_ties_even() as i64).clamp(0, 511);
    let theta_quant = if phi_quant > 0 { (theta * phi_quant as f64 / (PI / 4.0)).round_ties_even() as i64 } else { 0 };
    let phi_theta = (phi_quant * phi_quant + theta_quant).clamp(0, 0x3FFFF) as u32;
    let cval = phi_theta | ((r_quant as u32) << 18) | signs;
    cval.to_le_bytes().to_vec()
}

fn decode_quat_threecomp16(d: &[u8], pos: usize) -> Res<Quat> {
    let frac = 1.0 / 32767.0;
    let (a, b, c, dd) = (read_u16(d, pos)?, read_u16(d, pos + 2)?, read_u16(d, pos + 4)?, read_u16(d, pos + 6)?);
    let f = |v: u16| (v as i64 - 32767) as f64 * frac;
    let (x, y, z) = (f(a), f(b), f(c));
    let w = (1.0 - (x * x + y * y + z * z)).max(0.0).sqrt();
    Ok([x, y, z, if dd & 0x8000 != 0 { -w } else { w }])
}

fn encode_quat_threecomp16(q: Quat) -> Vec<u8> {
    let enc = |v: f64| ((v * 32767.0 + 32767.0).round_ties_even().clamp(0.0, 65535.0) as u16).to_le_bytes();
    let d: u16 = if q[3] < 0.0 { 0x8000 } else { 0 };
    [enc(q[0]), enc(q[1]), enc(q[2]), d.to_le_bytes()].concat()
}

fn decode_quat_uncompressed(d: &[u8], pos: usize) -> Res<Quat> {
    Ok([
        read_f32(d, pos)? as f64,
        read_f32(d, pos + 4)? as f64,
        read_f32(d, pos + 8)? as f64,
        read_f32(d, pos + 12)? as f64,
    ])
}

pub fn decode_quaternion(data: &[u8], pos: usize, rot_quant: u8) -> Res<Quat> {
    match rot_quant {
        ROTQT_32BIT => decode_quat_32bit(data, pos),
        ROTQT_40BIT => decode_quat_40bit(data, pos),
        ROTQT_48BIT => decode_quat_48bit(data, pos),
        ROTQT_THREECOMP16 => decode_quat_threecomp16(data, pos),
        ROTQT_UNCOMPRESSED => decode_quat_uncompressed(data, pos),
        _ => Err(format!("Unknown rotation quantization type: {rot_quant}")),
    }
}

pub fn encode_quaternion(q: Quat, rot_quant: u8) -> Res<Vec<u8>> {
    Ok(match rot_quant {
        ROTQT_32BIT => encode_quat_32bit(q),
        ROTQT_40BIT => encode_quat_40bit(q),
        ROTQT_48BIT => encode_quat_48bit(q),
        ROTQT_THREECOMP16 => encode_quat_threecomp16(q),
        ROTQT_UNCOMPRESSED => q.iter().flat_map(|c| (*c as f32).to_le_bytes()).collect(),
        _ => return Err(format!("Unknown rotation quantization type: {rot_quant}")),
    })
}

#[derive(Debug, Clone, Default)]
struct PosSplineInfo {
    knots_end: usize,
    /// (axis, min, max) per dynamic axis, in axis order.
    dynamic_axes: Vec<(usize, f64, f64)>,
    static_values: [Option<f64>; 3],
    cps_start: usize,
    num_cps: usize,
    quant: u8,
}

#[derive(Debug, Clone)]
pub struct SplinePatcher {
    pub blob: Vec<u8>,
    pub num_transform_tracks: usize,
    pub num_float_tracks: usize,
    pub num_blocks: usize,
    pub block_offsets: Vec<usize>,
    pub max_frames_per_block: usize,
    pub track_masks: Vec<TrackMask>,
}

impl SplinePatcher {
    pub fn new(
        blob: Vec<u8>,
        num_transform_tracks: usize,
        num_float_tracks: usize,
        num_blocks: usize,
        block_offsets: Vec<usize>,
        max_frames_per_block: usize,
    ) -> Res<Self> {
        let mut p = Self {
            blob,
            num_transform_tracks,
            num_float_tracks,
            num_blocks,
            block_offsets,
            max_frames_per_block,
            track_masks: Vec::new(),
        };
        let mut pos = p.block_offsets.first().copied().unwrap_or(0);
        for _ in 0..num_transform_tracks {
            let b = p.blob.get(pos..pos + 4).ok_or("track mask out of range")?;
            p.track_masks.push(parse_track_mask([b[0], b[1], b[2], b[3]]));
            pos += 4;
        }
        Ok(p)
    }

    pub fn from_hkx_file(file: &HkxFile) -> Res<Self> {
        let anim = file
            .objects()
            .iter()
            .find(|o| o.class_name.contains("SplineCompressed"))
            .ok_or("No hkaSplineCompressedAnimation found in HKXFile")?;
        let int = |name: &str, default: i128| super::direct_int(anim, name, default);
        let block_offsets: Vec<usize> = int_array(anim, "blockOffsets")
            .filter(|v| !v.is_empty())
            .map(|v| v.into_iter().map(|x| x as usize).collect())
            .unwrap_or_else(|| vec![0]);
        let blob = int_array(anim, "data").map(|v| v.into_iter().map(|b| (b & 0xFF) as u8).collect()).unwrap_or_default();
        Self::new(
            blob,
            int("numberOfTransformTracks", 0) as usize,
            int("numberOfFloatTracks", 0) as usize,
            int("numBlocks", 1) as usize,
            block_offsets,
            int("maxFramesPerBlock", 255) as usize,
        )
    }

    pub fn write_to_hkx_file(&self, file: &mut HkxFile) -> Res<()> {
        let anim = find_object_mut(file, "hkaSplineCompressedAnimation")
            .ok_or("No hkaSplineCompressedAnimation found in HKXFile")?;
        let Some(HkxValue::Array(items)) = super::member_mut(anim, "data") else {
            return Err("hkaSplineCompressedAnimation has no 'data' array member".into());
        };
        let tpl = items.first().cloned().unwrap_or(HkxValue::U8(0));
        *items = self.blob.iter().map(|&b| super::int_like(&tpl, b as i128)).collect();
        Ok(())
    }

    fn data_start(&self, block_idx: usize) -> usize {
        let start = self.block_offsets.get(block_idx).copied().unwrap_or(0);
        align(start + 4 * self.num_transform_tracks + self.num_float_tracks, 4)
    }

    /// Skips the num_items/degree/knots header; returns (num_items, position after the knots).
    fn skip_spline_header(&self, pos: usize) -> Res<(usize, usize)> {
        let num_items = read_u16(&self.blob, pos)? as usize;
        let degree = *self.blob.get(pos + 2).ok_or("read out of range")? as usize;
        Ok((num_items, pos + 3 + num_items + degree + 2))
    }

    fn parse_pos_spline_at(&self, pos: usize, mask: &TrackMask) -> Res<PosSplineInfo> {
        let (num_items, knots_end) = self.skip_spline_header(pos)?;
        let mut pos = align(knots_end, 4);
        let mut info = PosSplineInfo { knots_end, quant: mask.pos_quant, ..Default::default() };
        for comp in 0..3 {
            if mask.pos_flags & (SPLINE_X << comp) != 0 {
                let mn = read_f32(&self.blob, pos)? as f64;
                let mx = read_f32(&self.blob, pos + 4)? as f64;
                pos += 8;
                info.dynamic_axes.push((comp, mn, mx));
            } else if mask.pos_flags & (STATIC_X << comp) != 0 {
                info.static_values[comp] = Some(read_f32(&self.blob, pos)? as f64);
                pos += 4;
            }
        }
        info.num_cps = num_items + 1;
        info.cps_start = pos;
        Ok(info)
    }

    fn skip_spline_with_scalars(&self, pos: usize, flags: u8, quant: u8) -> Res<usize> {
        let (num_items, knots_end) = self.skip_spline_header(pos)?;
        let mut pos = align(knots_end, 4);
        for comp in 0..3 {
            if flags & (SPLINE_X << comp) != 0 {
                pos += 8;
            } else if flags & (STATIC_X << comp) != 0 {
                pos += 4;
            }
        }
        pos += (num_items + 1) * scalar_size(quant) * count_bits(flags, 0xF0);
        Ok(align(pos, 4))
    }

    fn skip_pos_spline(&self, pos: usize, mask: &TrackMask) -> Res<usize> {
        self.skip_spline_with_scalars(pos, mask.pos_flags, mask.pos_quant)
    }

    fn skip_rotation(&self, pos: usize, mask: &TrackMask) -> Res<usize> {
        let size = rot_size(mask.rot_quant);
        Ok(match mask.rot_type {
            TrackKind::Spline => {
                let (num_items, knots_end) = self.skip_spline_header(pos)?;
                let pos = align(knots_end, rot_alignment(mask.rot_quant));
                align(pos + (num_items + 1) * size, 4)
            }
            TrackKind::Static => align(align(pos, rot_alignment(mask.rot_quant)) + size, 4),
            TrackKind::Identity => pos,
        })
    }

    fn skip_scale(&self, pos: usize, mask: &TrackMask) -> Res<usize> {
        match mask.scale_type {
            TrackKind::Spline => self.skip_spline_with_scalars(pos, mask.scale_flags, mask.scale_quant),
            TrackKind::Static => Ok(pos + count_bits(mask.scale_flags, 0x0F) * 4),
            TrackKind::Identity => Ok(pos),
        }
    }

    fn walk_to_track_pos(&self, target: usize, block_idx: usize) -> Res<Option<PosSplineInfo>> {
        let mut pos = self.data_start(block_idx);
        for (track_idx, mask) in self.track_masks.iter().enumerate() {
            match mask.pos_type {
                TrackKind::Spline => {
                    if track_idx == target {
                        return self.parse_pos_spline_at(pos, mask).map(Some);
                    }
                    pos = self.skip_pos_spline(pos, mask)?;
                }
                TrackKind::Static => {
                    if track_idx == target {
                        return Ok(None);
                    }
                    pos += count_bits(mask.pos_flags, 0x0F) * 4;
                }
                TrackKind::Identity => {}
            }
            pos = self.skip_rotation(pos, mask)?;
            pos = self.skip_scale(pos, mask)?;
        }
        Ok(None)
    }

    /// Start of the rotation data for `target`; `None` when its rotation is identity.
    fn walk_to_rotation(&self, target: usize, block_idx: usize) -> Res<Option<usize>> {
        let mut pos = self.data_start(block_idx);
        for (track_idx, mask) in self.track_masks.iter().enumerate() {
            match mask.pos_type {
                TrackKind::Spline => pos = self.skip_pos_spline(pos, mask)?,
                TrackKind::Static => pos += count_bits(mask.pos_flags, 0x0F) * 4,
                TrackKind::Identity => {}
            }
            if track_idx == target {
                return Ok((mask.rot_type != TrackKind::Identity).then_some(pos));
            }
            pos = self.skip_rotation(pos, mask)?;
            pos = self.skip_scale(pos, mask)?;
        }
        Ok(None)
    }

    fn mask(&self, track: usize) -> Res<TrackMask> {
        self.track_masks.get(track).copied().ok_or_else(|| format!("track {track} out of range"))
    }

    pub fn translation_cps(&self, track: usize, block_idx: usize) -> Res<Vec<Vec3>> {
        let mask = self.mask(track)?;
        let info = match self.walk_to_track_pos(track, block_idx)? {
            Some(info) if mask.pos_type == TrackKind::Spline => info,
            _ => return Ok(Vec::new()),
        };
        let sz = scalar_size(info.quant);
        let mut cp_pos = info.cps_start;
        let mut out = Vec::with_capacity(info.num_cps);
        for _ in 0..info.num_cps {
            let mut vals = [0.0; 3];
            for (axis, v) in info.static_values.iter().enumerate() {
                if let Some(v) = v {
                    vals[axis] = *v;
                }
            }
            for &(axis, mn, mx) in &info.dynamic_axes {
                vals[axis] = decode_scalar(&self.blob, cp_pos, mn, mx, info.quant)?;
                cp_pos += sz;
            }
            out.push(vals);
        }
        Ok(out)
    }

    /// Adds `delta` to a spline position track, widening its range and re-quantizing.
    /// A non-spline track is a no-op (only a warning is logged).
    pub fn offset_translation(&mut self, track: usize, delta: Vec3, block_idx: usize) -> Res<()> {
        let mask = self.mask(track)?;
        let info = match self.walk_to_track_pos(track, block_idx)? {
            Some(info) if mask.pos_type == TrackKind::Spline => info,
            _ => return Ok(()),
        };
        let cps = self.translation_cps(track, block_idx)?;
        if cps.is_empty() {
            return Ok(());
        }
        let new_cps: Vec<Vec3> = cps.iter().map(|c| [c[0] + delta[0], c[1] + delta[1], c[2] + delta[2]]).collect();

        let mut ranges = [(0.0, 0.0); 3];
        for &(axis, _, _) in &info.dynamic_axes {
            let mn = new_cps.iter().map(|c| c[axis]).fold(f64::INFINITY, f64::min);
            let mut mx = new_cps.iter().map(|c| c[axis]).fold(f64::NEG_INFINITY, f64::max);
            if (mx - mn).abs() < 1e-10 {
                mx = mn + 1e-6;
            }
            ranges[axis] = (mn, mx);
        }

        let mut range_pos = align(info.knots_end, 4);
        for comp in 0..3 {
            if mask.pos_flags & (SPLINE_X << comp) != 0 {
                self.put(range_pos, &(ranges[comp].0 as f32).to_le_bytes())?;
                self.put(range_pos + 4, &(ranges[comp].1 as f32).to_le_bytes())?;
                range_pos += 8;
            } else if mask.pos_flags & (STATIC_X << comp) != 0 {
                let old = read_f32(&self.blob, range_pos)? as f64;
                self.put(range_pos, &((old + delta[comp]) as f32).to_le_bytes())?;
                range_pos += 4;
            }
        }

        let mut cp_pos = info.cps_start;
        for cp in &new_cps {
            for &(axis, _, _) in &info.dynamic_axes {
                let enc = encode_scalar(cp[axis], ranges[axis].0, ranges[axis].1, info.quant);
                self.put(cp_pos, &enc)?;
                cp_pos += enc.len();
            }
        }
        Ok(())
    }

    fn put(&mut self, pos: usize, bytes: &[u8]) -> Res<()> {
        self.blob.get_mut(pos..pos + bytes.len()).ok_or("write out of range")?.copy_from_slice(bytes);
        Ok(())
    }

    /// Position of the first rotation control point and the control point count.
    fn rotation_cps_start(&self, pos: usize, mask: &TrackMask) -> Res<(usize, usize)> {
        let (num_items, knots_end) = self.skip_spline_header(pos)?;
        Ok((align(knots_end, rot_alignment(mask.rot_quant)), num_items + 1))
    }

    pub fn rotation_cps(&self, track: usize, block_idx: usize) -> Res<Vec<Quat>> {
        let mask = self.mask(track)?;
        if mask.rot_type != TrackKind::Spline {
            return Ok(Vec::new());
        }
        let Some(pos) = self.walk_to_rotation(track, block_idx)? else { return Ok(Vec::new()) };
        let (mut pos, num_cps) = self.rotation_cps_start(pos, &mask)?;
        let size = rot_size(mask.rot_quant);
        let mut out = Vec::with_capacity(num_cps);
        for _ in 0..num_cps {
            out.push(decode_quaternion(&self.blob, pos, mask.rot_quant)?);
            pos += size;
        }
        Ok(out)
    }

    /// Static value, first control point, or identity.
    pub fn single_rotation(&self, track: usize, block_idx: usize) -> Res<Quat> {
        const IDENTITY: Quat = [0.0, 0.0, 0.0, 1.0];
        let Some(mask) = self.track_masks.get(track).copied() else { return Ok(IDENTITY) };
        if mask.rot_type == TrackKind::Identity {
            return Ok(IDENTITY);
        }
        let Some(pos) = self.walk_to_rotation(track, block_idx)? else { return Ok(IDENTITY) };
        let pos = if mask.rot_type == TrackKind::Static {
            align(pos, rot_alignment(mask.rot_quant))
        } else {
            self.rotation_cps_start(pos, &mask)?.0
        };
        decode_quaternion(&self.blob, pos, mask.rot_quant)
    }

    /// Pre-multiplies every control point by `delta_q`. A non-spline track is a no-op.
    pub fn offset_rotation(&mut self, track: usize, delta_q: Quat, block_idx: usize) -> Res<()> {
        let mask = self.mask(track)?;
        if mask.rot_type != TrackKind::Spline {
            return Ok(());
        }
        let Some(pos) = self.walk_to_rotation(track, block_idx)? else { return Ok(()) };
        let (mut pos, num_cps) = self.rotation_cps_start(pos, &mask)?;
        let size = rot_size(mask.rot_quant);
        for _ in 0..num_cps {
            let old_q = decode_quaternion(&self.blob, pos, mask.rot_quant)?;
            let new_q = quat_normalize(quat_multiply(delta_q, old_q));
            let enc = encode_quaternion(new_q, mask.rot_quant)?;
            self.put(pos, &enc)?;
            pos += size;
        }
        Ok(())
    }
}
