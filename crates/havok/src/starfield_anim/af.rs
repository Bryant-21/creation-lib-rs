use std::path::Path;

use super::rig::RigData;
use crate::error::{HavokError, HavokResult};

const HEADER_SIZE: usize = 64;
const ASSUMED_FPS: f64 = 30.0;

#[derive(Debug, Clone, PartialEq)]
pub struct AfData {
    pub magic: u64,
    pub header_rotation_xyzw: [f32; 4],
    pub header_translation: [f32; 3],
    pub flags: u8,
    pub version: i16,
    pub bone_count: u16,
    pub frame_count: u16,
    pub duration: f64,
    pub index_atlas_count: u16,
    pub fill_count: u16,
    pub preamble_offset: u16,
    pub short_key_counters: bool,
    pub short_key_frame_entries: bool,
    pub has_scalar: bool,
}

pub fn parse_af(path: &Path) -> HavokResult<AfData> {
    let data = source_vfs::read(path).map_err(|source| HavokError::Io {
        path: path.display().to_string(),
        operation: "read Starfield animation",
        source,
    })?;
    parse_af_bytes(&data)
}

pub fn parse_af_bytes(data: &[u8]) -> HavokResult<AfData> {
    if data.len() < HEADER_SIZE {
        return Err(HavokError::InvalidInput(format!(
            "Starfield .af is {} bytes, shorter than its {HEADER_SIZE}-byte header",
            data.len()
        )));
    }

    let flags = data[36];
    let frame_count = u16_at(data, 44);
    Ok(AfData {
        magic: u64::from_le_bytes(data[0..8].try_into().unwrap()),
        header_rotation_xyzw: [
            f32_at(data, 12),
            f32_at(data, 16),
            f32_at(data, 20),
            f32_at(data, 8),
        ],
        header_translation: [f32_at(data, 24), f32_at(data, 28), f32_at(data, 32)],
        flags,
        version: i16::from_le_bytes(data[40..42].try_into().unwrap()),
        bone_count: u16_at(data, 42),
        frame_count,
        duration: f64::from(frame_count) / ASSUMED_FPS,
        index_atlas_count: u16_at(data, 46),
        fill_count: u16_at(data, 48),
        preamble_offset: u16_at(data, 50),
        short_key_counters: flags & 0x02 != 0,
        short_key_frame_entries: flags & 0x04 != 0,
        has_scalar: flags & 0x08 != 0,
    })
}

fn u16_at(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..][..2].try_into().unwrap())
}

fn f32_at(data: &[u8], offset: usize) -> f32 {
    f32::from_le_bytes(data[offset..][..4].try_into().unwrap())
}

// Keyframe codec. Layout checked against the vanilla corpus (all 19,372 files decode with the last byte consumed exactly):
//
// header (64): magic u64 | root rotation w,x,y,z f32 | root translation f32x3 | flags u8 + 3 zero
//   | version i16 (5) | bone_count u16 (span covered by the atlas) | frame_count u16
//   | atlas byte count u16 | hash track count u16 | preamble byte count u16 | 3 f32 (unknown; kept)
// preamble: opaque per-frame float curves (kept verbatim; their inner layout varies)
// hash table: u32 per extra track not addressed by rig index (name hashes, e.g. weapon parts)
// atlas: u8 pairs (skip, take) over rig bone indices; tracks exist for "take" bones only
// tracks: one per atlas bone in ascending order, then one per hash. Each track:
//   counts rotKeys, rotRuns, transKeys, transRuns, scalarKeys, priorityKeys
//     (u8, or u16 aligned to 2 when flags bit 1 is set)
//   frame lists for rotation, translation, scalar, priority keys
//     (u8, or u16 aligned to 2 when flags bit 2 is set; vanilla sets it iff frame_count > 255)
//   rotation suffixes i8x3 per key, then rotation runs of 4 bytes: three prefix bytes
//     (bit 7 = suffix scale x8, bits 0-6 = signed prefix) and one byte (bits 6-7 = dropped
//     component x/y/z/w, bits 0-5 = run length - 1)
//   translation suffixes i8x3 per key, align 2, runs of (prefix i16x3, key count u16)
//   align 2, scalar i16 per key (value * 5000; flags bit 3 marks a file that has any)
//   priority u8 per key
// Kept rotation components are the other three in x,y,z,w order. Frames are 30 fps per the .afx event frames.
const LOW_ROT: f64 = std::f64::consts::FRAC_1_SQRT_2 / 64.0;
const HIGH_ROT: f64 = std::f64::consts::FRAC_1_SQRT_2 / 16384.0;
const SCALAR_SCALE: f64 = 5000.0;
const VERSION: i16 = 5;
const FLAG_SHORT_COUNTS: u8 = 0x02;
const FLAG_SHORT_FRAMES: u8 = 0x04;
const FLAG_HAS_SCALAR: u8 = 0x08;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AfKey<T> {
    pub frame: u16,
    pub value: T,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfTarget {
    Bone(u16),
    NameHash(u32),
}

#[derive(Debug, Clone, PartialEq)]
pub struct AfTrack {
    pub target: AfTarget,
    pub rotations: Vec<AfKey<[f32; 4]>>,
    /// Metres.
    pub translations: Vec<AfKey<[f32; 3]>>,
    pub scalars: Vec<AfKey<f32>>,
    pub priorities: Vec<AfKey<u8>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AfClip {
    pub frame_count: u16,
    pub root_rotation_xyzw: [f32; 4],
    /// Total root displacement over the clip, metres.
    pub root_translation: [f32; 3],
    pub header_extra: [f32; 3],
    pub preamble: Vec<u8>,
    pub tracks: Vec<AfTrack>,
}

impl AfTrack {
    /// Local rotation at `frame`; keys are blended by normalised lerp. `None` when untracked.
    pub fn rotation_at(&self, frame: u16) -> Option<[f32; 4]> {
        sample(&self.rotations, frame, |a, b, t| {
            let sign = if dot4(a, b) < 0.0 { -1.0 } else { 1.0 };
            let q: [f32; 4] = std::array::from_fn(|i| a[i] + (sign * b[i] - a[i]) * t);
            let length = dot4(&q, &q).sqrt();
            q.map(|c| c / length)
        })
    }

    pub fn translation_at(&self, frame: u16) -> Option<[f32; 3]> {
        sample(&self.translations, frame, |a, b, t| {
            std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
        })
    }

    pub fn scalar_at(&self, frame: u16) -> Option<f32> {
        sample(&self.scalars, frame, |a, b, t| a + (b - a) * t)
    }
}

fn sample<T: Copy>(keys: &[AfKey<T>], frame: u16, lerp: impl Fn(&T, &T, f32) -> T) -> Option<T> {
    let next = keys.partition_point(|key| key.frame <= frame);
    match (next.checked_sub(1).map(|i| &keys[i]), keys.get(next)) {
        (None, first) => first.map(|key| key.value),
        (Some(prev), None) => Some(prev.value),
        (Some(prev), Some(next)) => {
            let t = f32::from(frame - prev.frame) / f32::from(next.frame - prev.frame);
            Some(lerp(&prev.value, &next.value, t))
        }
    }
}

fn dot4(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn take(&mut self, len: usize) -> HavokResult<&[u8]> {
        let bytes = self.data.get(self.pos..self.pos + len).ok_or_else(|| {
            HavokError::InvalidInput(format!(
                "Starfield .af truncated: need {len} bytes at offset {}",
                self.pos
            ))
        })?;
        self.pos += len;
        Ok(bytes)
    }

    fn u8(&mut self) -> HavokResult<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> HavokResult<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn i16(&mut self) -> HavokResult<i16> {
        Ok(self.u16()? as i16)
    }

    fn align2(&mut self) {
        self.pos += self.pos % 2;
    }

    fn i8x3(&mut self) -> HavokResult<[i8; 3]> {
        let bytes = self.take(3)?;
        Ok([bytes[0] as i8, bytes[1] as i8, bytes[2] as i8])
    }

    fn frames(&mut self, count: usize, wide: bool) -> HavokResult<Vec<u16>> {
        (0..count)
            .map(|_| {
                if wide {
                    self.u16()
                } else {
                    self.u8().map(u16::from)
                }
            })
            .collect()
    }
}

fn invalid(message: String) -> HavokError {
    HavokError::InvalidInput(format!("Starfield .af: {message}"))
}

pub fn decode_af(data: &[u8], rig: &RigData) -> HavokResult<AfClip> {
    let header = parse_af_bytes(data)?;
    if header.flags & !(FLAG_SHORT_COUNTS | FLAG_SHORT_FRAMES | FLAG_HAS_SCALAR) != 0 {
        return Err(invalid(format!("unsupported flags {:#04x}", header.flags)));
    }
    let wide_counts = header.short_key_counters;
    let wide_frames = header.short_key_frame_entries;
    let mut reader = Reader {
        data,
        pos: HEADER_SIZE,
    };
    let preamble = reader.take(usize::from(header.preamble_offset))?.to_vec();
    let hashes: Vec<u32> = (0..header.fill_count)
        .map(|_| Ok(u32::from_le_bytes(reader.take(4)?.try_into().unwrap())))
        .collect::<HavokResult<_>>()?;
    let atlas = reader.take(usize::from(header.index_atlas_count))?.to_vec();
    if !atlas.len().is_multiple_of(2) {
        return Err(invalid(format!("odd index atlas length {}", atlas.len())));
    }
    let mut targets = Vec::new();
    let mut bone = 0u16;
    for pair in atlas.chunks(2) {
        bone += u16::from(pair[0]);
        targets.extend((bone..bone + u16::from(pair[1])).map(AfTarget::Bone));
        bone += u16::from(pair[1]);
    }
    targets.extend(hashes.into_iter().map(AfTarget::NameHash));

    let low = f64::from(rig.low_precision);
    let high = f64::from(rig.high_precision);
    let mut tracks = Vec::with_capacity(targets.len());
    for target in targets {
        if wide_counts {
            reader.align2();
        }
        let mut counts = [0usize; 6];
        for count in &mut counts {
            *count = if wide_counts {
                usize::from(reader.u16()?)
            } else {
                usize::from(reader.u8()?)
            };
        }
        let [
            rot_keys,
            rot_runs,
            trans_keys,
            trans_runs,
            scalar_keys,
            priority_keys,
        ] = counts;
        if wide_frames && rot_keys + trans_keys + scalar_keys + priority_keys > 0 {
            reader.align2();
        }
        let rot_frames = reader.frames(rot_keys, wide_frames)?;
        let trans_frames = reader.frames(trans_keys, wide_frames)?;
        let scalar_frames = reader.frames(scalar_keys, wide_frames)?;
        let priority_frames = reader.frames(priority_keys, wide_frames)?;

        let rot_suffixes = (0..rot_keys)
            .map(|_| reader.i8x3())
            .collect::<HavokResult<Vec<_>>>()?;
        let mut rotations = Vec::with_capacity(rot_keys);
        for _ in 0..rot_runs {
            let run = reader.take(4)?;
            let (prefixes, control) = ([run[0], run[1], run[2]], run[3]);
            for _ in 0..=(control & 0x3f) {
                let suffix = rot_suffixes
                    .get(rotations.len())
                    .ok_or_else(|| invalid("rotation runs exceed keys".into()))?;
                let kept: [f64; 3] = std::array::from_fn(|i| {
                    let prefix = ((prefixes[i] << 1) as i8 >> 1) as f64;
                    let scale = if prefixes[i] & 0x80 != 0 { 8.0 } else { 1.0 };
                    LOW_ROT * prefix + HIGH_ROT * f64::from(suffix[i]) * scale
                });
                let frame = rot_frames[rotations.len()];
                rotations.push(AfKey {
                    frame,
                    value: expand_quaternion(usize::from(control >> 6), kept),
                });
            }
        }
        if rotations.len() != rot_keys {
            return Err(invalid(format!(
                "rotation runs cover {} of {rot_keys} keys",
                rotations.len()
            )));
        }

        let trans_suffixes = (0..trans_keys)
            .map(|_| reader.i8x3())
            .collect::<HavokResult<Vec<_>>>()?;
        if trans_runs > 0 {
            reader.align2();
        }
        let mut translations = Vec::with_capacity(trans_keys);
        for _ in 0..trans_runs {
            let prefix = [reader.i16()?, reader.i16()?, reader.i16()?];
            for _ in 0..reader.u16()? {
                let suffix = trans_suffixes
                    .get(translations.len())
                    .ok_or_else(|| invalid("translation runs exceed keys".into()))?;
                let value = std::array::from_fn(|i| {
                    (f64::from(prefix[i]) * low + f64::from(suffix[i]) * high) as f32
                });
                translations.push(AfKey {
                    frame: trans_frames[translations.len()],
                    value,
                });
            }
        }
        if translations.len() != trans_keys {
            return Err(invalid(format!(
                "translation runs cover {} of {trans_keys} keys",
                translations.len()
            )));
        }

        if scalar_keys > 0 {
            reader.align2();
        }
        let scalars = scalar_frames
            .into_iter()
            .map(|frame| {
                Ok(AfKey {
                    frame,
                    value: (f64::from(reader.i16()?) / SCALAR_SCALE) as f32,
                })
            })
            .collect::<HavokResult<_>>()?;
        let priorities = priority_frames
            .into_iter()
            .map(|frame| {
                Ok(AfKey {
                    frame,
                    value: reader.u8()?,
                })
            })
            .collect::<HavokResult<_>>()?;
        tracks.push(AfTrack {
            target,
            rotations,
            translations,
            scalars,
            priorities,
        });
    }
    if reader.pos != data.len() {
        return Err(invalid(format!(
            "{} trailing bytes after the last track",
            data.len() - reader.pos
        )));
    }
    Ok(AfClip {
        frame_count: header.frame_count,
        root_rotation_xyzw: header.header_rotation_xyzw,
        root_translation: header.header_translation,
        header_extra: [f32_at(data, 52), f32_at(data, 56), f32_at(data, 60)],
        preamble,
        tracks,
    })
}

fn expand_quaternion(dropped: usize, kept: [f64; 3]) -> [f32; 4] {
    let mut q = [0.0f64; 4];
    let mut kept_values = kept.into_iter();
    for (index, component) in q.iter_mut().enumerate() {
        if index != dropped {
            *component = kept_values.next().unwrap();
        }
    }
    q[dropped] = (1.0 - kept.iter().map(|c| c * c).sum::<f64>())
        .max(0.0)
        .sqrt();
    q.map(|c| c as f32)
}

pub fn encode_af(clip: &AfClip, rig: &RigData) -> Vec<u8> {
    let mut bone_tracks: Vec<(u16, &AfTrack)> = clip
        .tracks
        .iter()
        .filter_map(|track| match track.target {
            AfTarget::Bone(bone) => Some((bone, track)),
            AfTarget::NameHash(_) => None,
        })
        .collect();
    bone_tracks.sort_by_key(|(bone, _)| *bone);
    let hash_tracks: Vec<(u32, &AfTrack)> = clip
        .tracks
        .iter()
        .filter_map(|track| match track.target {
            AfTarget::NameHash(hash) => Some((hash, track)),
            AfTarget::Bone(_) => None,
        })
        .collect();

    let mut atlas = Vec::new();
    let mut covered = 0u16;
    let mut index = 0;
    while index < bone_tracks.len() {
        let start = bone_tracks[index].0;
        let mut end = start + 1;
        while index + 1 < bone_tracks.len() && bone_tracks[index + 1].0 == end {
            index += 1;
            end += 1;
        }
        index += 1;
        let (mut skip, mut take) = (start - covered, end - start);
        while skip > 255 {
            atlas.extend([255, 0]);
            skip -= 255;
        }
        while take > 255 {
            atlas.extend([skip as u8, 255]);
            skip = 0;
            take -= 255;
        }
        atlas.extend([skip as u8, take as u8]);
        covered = end;
    }

    let ordered: Vec<&AfTrack> = bone_tracks
        .iter()
        .map(|(_, t)| *t)
        .chain(hash_tracks.iter().map(|(_, t)| *t))
        .collect();
    let encoded: Vec<EncodedTrack> = ordered
        .iter()
        .map(|track| EncodedTrack::new(track, rig))
        .collect();
    let wide_counts = encoded
        .iter()
        .any(|track| track.counts().iter().any(|&count| count > 255));
    let wide_frames = clip.frame_count > 255;
    let has_scalar = encoded.iter().any(|track| !track.scalars.is_empty());
    let flags = if wide_counts { FLAG_SHORT_COUNTS } else { 0 }
        | if wide_frames { FLAG_SHORT_FRAMES } else { 0 }
        | if has_scalar { FLAG_HAS_SCALAR } else { 0 };

    let mut out = vec![0u8; HEADER_SIZE];
    let [x, y, z, w] = clip.root_rotation_xyzw;
    for (slot, value) in [w, x, y, z]
        .into_iter()
        .chain(clip.root_translation)
        .enumerate()
    {
        out[8 + slot * 4..][..4].copy_from_slice(&value.to_le_bytes());
    }
    out[36] = flags;
    out[40..42].copy_from_slice(&VERSION.to_le_bytes());
    for (slot, value) in [
        covered,
        clip.frame_count,
        atlas.len() as u16,
        hash_tracks.len() as u16,
        clip.preamble.len() as u16,
    ]
    .into_iter()
    .enumerate()
    {
        out[42 + slot * 2..][..2].copy_from_slice(&value.to_le_bytes());
    }
    for (slot, value) in clip.header_extra.iter().enumerate() {
        out[52 + slot * 4..][..4].copy_from_slice(&value.to_le_bytes());
    }
    out.extend_from_slice(&clip.preamble);
    for (hash, _) in &hash_tracks {
        out.extend_from_slice(&hash.to_le_bytes());
    }
    out.extend_from_slice(&atlas);

    let align2 = |out: &mut Vec<u8>| {
        if !out.len().is_multiple_of(2) {
            out.push(0);
        }
    };
    for (track, encoded) in ordered.iter().zip(&encoded) {
        let counts = encoded.counts();
        if wide_counts {
            align2(&mut out);
            for count in counts {
                out.extend_from_slice(&(count as u16).to_le_bytes());
            }
        } else {
            out.extend(counts.map(|count| count as u8));
        }
        let frames = track
            .rotations
            .iter()
            .map(|k| k.frame)
            .chain(track.translations.iter().map(|k| k.frame))
            .chain(track.scalars.iter().map(|k| k.frame))
            .chain(track.priorities.iter().map(|k| k.frame));
        if wide_frames && counts[0] + counts[2] + counts[4] + counts[5] > 0 {
            align2(&mut out);
        }
        for frame in frames {
            if wide_frames {
                out.extend_from_slice(&frame.to_le_bytes());
            } else {
                out.push(frame as u8);
            }
        }
        out.extend(encoded.rot_suffixes.iter().flatten().map(|&s| s as u8));
        for (record, run) in &encoded.rot_runs {
            out.extend_from_slice(&record[..3]);
            out.push(record[3] | (run - 1));
        }
        out.extend(encoded.trans_suffixes.iter().flatten().map(|&s| s as u8));
        if !encoded.trans_runs.is_empty() {
            align2(&mut out);
        }
        for (prefix, run) in &encoded.trans_runs {
            for value in prefix {
                out.extend_from_slice(&value.to_le_bytes());
            }
            out.extend_from_slice(&run.to_le_bytes());
        }
        if !encoded.scalars.is_empty() {
            align2(&mut out);
        }
        for value in &encoded.scalars {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend(track.priorities.iter().map(|key| key.value));
    }
    out
}

struct EncodedTrack {
    rot_suffixes: Vec<[i8; 3]>,
    /// Prefix bytes + dropped-component bits, and the run length (1..=64).
    rot_runs: Vec<([u8; 4], u8)>,
    trans_suffixes: Vec<[i8; 3]>,
    trans_runs: Vec<([i16; 3], u16)>,
    scalars: Vec<i16>,
    priority_keys: usize,
}

impl EncodedTrack {
    fn new(track: &AfTrack, rig: &RigData) -> Self {
        // Vanilla rounds each key to its own prefix and folds keys with equal unclamped prefixes into runs (two clamped keys
        // at 64 and 65 stay separate runs), then switches a run component to the coarse scale when any of its keys overflows the fine one.
        let keys: Vec<_> = track
            .rotations
            .iter()
            .map(|key| split_rotation(key.value))
            .collect();
        let mut rot_suffixes = Vec::with_capacity(keys.len());
        let mut rot_runs: Vec<([u8; 4], u8)> = Vec::new();
        let mut start = 0;
        while start < keys.len() {
            let mut end = start + 1;
            while end < keys.len()
                && end - start < 64
                && keys[end].0 == keys[start].0
                && keys[end].1 == keys[start].1
            {
                end += 1;
            }
            let mut record = keys[start].0;
            for slot in 0..3 {
                let prefix = f64::from((record[slot] << 1) as i8 >> 1);
                let fine = |kept: &[f64; 3]| ((kept[slot] - prefix * LOW_ROT) / HIGH_ROT).round();
                if keys[start..end]
                    .iter()
                    .any(|(_, _, kept)| fine(kept).abs() > 127.0)
                {
                    record[slot] |= 0x80;
                }
            }
            for (_, _, kept) in &keys[start..end] {
                rot_suffixes.push(std::array::from_fn(|slot| {
                    let prefix = f64::from((record[slot] << 1) as i8 >> 1);
                    let scale = if record[slot] & 0x80 != 0 { 8.0 } else { 1.0 };
                    ((kept[slot] - prefix * LOW_ROT) / (HIGH_ROT * scale))
                        .round()
                        .clamp(-128.0, 127.0) as i8
                }));
            }
            rot_runs.push((record, (end - start) as u8));
            start = end;
        }
        let low = f64::from(rig.low_precision);
        let high = f64::from(rig.high_precision);
        let mut trans_suffixes = Vec::new();
        let mut trans_runs: Vec<([i16; 3], u16)> = Vec::new();
        for key in &track.translations {
            let value = key.value.map(f64::from);
            let suffix_for = |prefix: [i16; 3]| -> [f64; 3] {
                std::array::from_fn(|i| ((value[i] - f64::from(prefix[i]) * low) / high).round())
            };
            // Vanilla keeps the previous run's prefix while the suffixes can still reach the value, otherwise truncates toward zero.
            let prefix = trans_runs
                .last()
                .map(|(prefix, _)| *prefix)
                .filter(|prefix| {
                    suffix_for(*prefix)
                        .iter()
                        .all(|s| (-128.0..=127.0).contains(s))
                })
                .unwrap_or_else(|| {
                    value.map(|v| truncate_steps(v / low).clamp(-32768.0, 32767.0) as i16)
                });
            let suffix = suffix_for(prefix).map(|s| s.clamp(-128.0, 127.0) as i8);
            trans_suffixes.push(suffix);
            match trans_runs.last_mut() {
                Some((last, run)) if *last == prefix && *run < u16::MAX => *run += 1,
                _ => trans_runs.push((prefix, 1)),
            }
        }
        let scalars = track
            .scalars
            .iter()
            .map(|key| {
                (f64::from(key.value) * SCALAR_SCALE)
                    .round()
                    .clamp(-32768.0, 32767.0) as i16
            })
            .collect();
        Self {
            rot_suffixes,
            rot_runs,
            trans_suffixes,
            trans_runs,
            scalars,
            priority_keys: track.priorities.len(),
        }
    }

    fn counts(&self) -> [usize; 6] {
        [
            self.rot_suffixes.len(),
            self.rot_runs.len(),
            self.trans_suffixes.len(),
            self.trans_runs.len(),
            self.scalars.len(),
            self.priority_keys,
        ]
    }
}

/// Truncation that ignores f32 noise, so a decoded 2.0 steps stored as 1.99999 stays 2.
fn truncate_steps(steps: f64) -> f64 {
    if (steps - steps.round()).abs() < 1e-4 {
        steps.round()
    } else {
        steps.trunc()
    }
}

/// Smallest-three: drop the largest component (w on ties), flipping the whole quaternion to make it positive. Returns the run record,
/// the prefixes before clamping, and the three kept components.
fn split_rotation(q: [f32; 4]) -> ([u8; 4], [i32; 3], [f64; 3]) {
    let q = q.map(f64::from);
    let (largest, magnitude) =
        q.iter()
            .map(|c| c.abs())
            .enumerate()
            .fold(
                (3, 0.0),
                |best, (i, m)| if m > best.1 { (i, m) } else { best },
            );
    let dropped = if magnitude > q[3].abs() { largest } else { 3 };
    let sign = if q[dropped] < 0.0 { -1.0 } else { 1.0 };
    let mut kept = [0.0f64; 3];
    for (slot, index) in (0..4).filter(|&i| i != dropped).enumerate() {
        kept[slot] = q[index] * sign;
    }
    let mut record = [0, 0, 0, (dropped as u8) << 6];
    let mut unclamped = [0i32; 3];
    for (slot, value) in kept.iter().enumerate() {
        unclamped[slot] = (value / LOW_ROT).round() as i32;
        record[slot] = unclamped[slot].clamp(-64, 63) as i8 as u8 & 0x7f;
    }
    (record, unclamped, kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Vec<u8> {
        let mut data = vec![0u8; HEADER_SIZE];
        data[0..8].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        data[8..12].copy_from_slice(&0.9f32.to_le_bytes());
        data[12..16].copy_from_slice(&0.1f32.to_le_bytes());
        data[16..20].copy_from_slice(&0.2f32.to_le_bytes());
        data[20..24].copy_from_slice(&0.3f32.to_le_bytes());
        data[24..28].copy_from_slice(&4.0f32.to_le_bytes());
        data[36] = 0b1010;
        data[40..42].copy_from_slice(&3i16.to_le_bytes());
        data[42..44].copy_from_slice(&12u16.to_le_bytes());
        data[44..46].copy_from_slice(&60u16.to_le_bytes());
        data[46..48].copy_from_slice(&5u16.to_le_bytes());
        data[48..50].copy_from_slice(&6u16.to_le_bytes());
        data[50..52].copy_from_slice(&7u16.to_le_bytes());
        data
    }

    #[test]
    fn parses_header_fields_and_flag_bits() {
        let af = parse_af_bytes(&header()).unwrap();

        assert_eq!(af.magic, 0x1122_3344_5566_7788);
        assert_eq!(af.header_rotation_xyzw, [0.1, 0.2, 0.3, 0.9]);
        assert_eq!(af.header_translation, [4.0, 0.0, 0.0]);
        assert_eq!(af.version, 3);
        assert_eq!(af.bone_count, 12);
        assert_eq!(af.frame_count, 60);
        assert_eq!(af.duration, 2.0);
        assert_eq!(
            (af.index_atlas_count, af.fill_count, af.preamble_offset),
            (5, 6, 7)
        );
        assert!(af.short_key_counters);
        assert!(!af.short_key_frame_entries);
        assert!(af.has_scalar);
    }

    fn human_precision() -> RigData {
        RigData {
            low_precision: 0.03125,
            high_precision: 0.00025,
            ..RigData::default()
        }
    }

    /// Bone 0 untracked-static, bone 1 one rotation key at 90 degrees about x (prefix 63 + coarse suffix 32).
    fn switch_stateb_idle() -> Vec<u8> {
        let mut data = vec![0u8; HEADER_SIZE];
        data[8..12].copy_from_slice(&1.0f32.to_le_bytes());
        data[40] = 5;
        data[42] = 2;
        data[44] = 11;
        data[46] = 2;
        data[56..60].copy_from_slice(&(-0.0f32).to_le_bytes());
        data.extend([
            0x00, 0x02, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0x00, 0x20, 0, 0, 0xbf, 0, 0, 0xc0,
        ]);
        data
    }

    #[test]
    fn decodes_vanilla_switch_pose_and_reencodes_byte_identical() {
        let data = switch_stateb_idle();
        let clip = decode_af(&data, &human_precision()).unwrap();

        assert_eq!(clip.frame_count, 11);
        assert_eq!(clip.tracks.len(), 2);
        assert_eq!(clip.tracks[0].target, AfTarget::Bone(0));
        assert!(clip.tracks[0].rotations.is_empty());
        let key = clip.tracks[1].rotations[0];
        assert_eq!(key.frame, 0);
        let half = std::f32::consts::FRAC_1_SQRT_2;
        for (got, want) in key.value.iter().zip([half, 0.0, 0.0, half]) {
            assert!((got - want).abs() < 1e-6, "{:?}", key.value);
        }
        assert_eq!(clip.tracks[1].rotation_at(7), Some(key.value));
        assert_eq!(encode_af(&clip, &human_precision()), data);
    }

    #[test]
    fn synthetic_clip_round_trips_every_channel() {
        let rig = human_precision();
        let clip = AfClip {
            frame_count: 300,
            root_rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
            root_translation: [0.0, 1.5, 0.0],
            header_extra: [0.0; 3],
            preamble: vec![2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            tracks: vec![
                AfTrack {
                    target: AfTarget::Bone(3),
                    rotations: vec![
                        AfKey {
                            frame: 0,
                            value: [0.0, 0.0, 0.0, 1.0],
                        },
                        AfKey {
                            frame: 280,
                            value: [0.9, 0.0, 0.0, -0.435_889_9],
                        },
                    ],
                    translations: vec![AfKey {
                        frame: 4,
                        value: [0.25, -1.0, 3.0],
                    }],
                    scalars: vec![AfKey {
                        frame: 2,
                        value: 0.75,
                    }],
                    priorities: vec![AfKey {
                        frame: 0,
                        value: 10,
                    }],
                },
                AfTrack {
                    target: AfTarget::NameHash(0xabd8_92db),
                    rotations: vec![],
                    translations: vec![],
                    scalars: vec![],
                    priorities: vec![AfKey { frame: 1, value: 3 }],
                },
            ],
        };
        let bytes = encode_af(&clip, &rig);
        let decoded = decode_af(&bytes, &rig).unwrap();
        assert_eq!(encode_af(&decoded, &rig), bytes);
        assert_within_half_step(&clip, &decoded, &rig).unwrap();
        // x is dropped (largest) and already positive, so w keeps its negative sign.
        assert!(decoded.tracks[0].rotations[1].value[3] < 0.0);
        assert_eq!(
            decoded.tracks[0].translation_at(100),
            Some(decoded.tracks[0].translations[0].value)
        );
    }

    fn assert_within_half_step(a: &AfClip, b: &AfClip, rig: &RigData) -> Result<(), String> {
        let rot_tol = (4.0 * HIGH_ROT) as f32 + 1e-6;
        let trans_tol = rig.high_precision / 2.0 + 1e-6;
        let scalar_tol = (0.5 / SCALAR_SCALE) as f32 + 1e-6;
        if (
            a.frame_count,
            a.root_rotation_xyzw,
            a.root_translation,
            &a.preamble,
        ) != (
            b.frame_count,
            b.root_rotation_xyzw,
            b.root_translation,
            &b.preamble,
        ) || a.tracks.len() != b.tracks.len()
        {
            return Err("header, preamble or track count differs".into());
        }
        for (ta, tb) in a.tracks.iter().zip(&b.tracks) {
            let frames = |keys: &mut dyn Iterator<Item = u16>| keys.collect::<Vec<_>>();
            if ta.target != tb.target
                || ta.priorities != tb.priorities
                || frames(&mut ta.rotations.iter().map(|k| k.frame))
                    != frames(&mut tb.rotations.iter().map(|k| k.frame))
                || frames(&mut ta.translations.iter().map(|k| k.frame))
                    != frames(&mut tb.translations.iter().map(|k| k.frame))
                || frames(&mut ta.scalars.iter().map(|k| k.frame))
                    != frames(&mut tb.scalars.iter().map(|k| k.frame))
            {
                return Err(format!("{:?}: key layout differs", ta.target));
            }
            for (ka, kb) in ta.rotations.iter().zip(&tb.rotations) {
                let sign = if dot4(&ka.value, &kb.value) < 0.0 {
                    -1.0
                } else {
                    1.0
                };
                // The largest component is rebuilt from the other three, so it carries their combined error.
                let largest = (0..4)
                    .max_by(|&i, &j| ka.value[i].abs().total_cmp(&ka.value[j].abs()))
                    .unwrap();
                let tolerance = |i: usize| if i == largest { 3.0 * rot_tol } else { rot_tol };
                if (0..4).any(|i| (ka.value[i] - sign * kb.value[i]).abs() > tolerance(i)) {
                    return Err(format!(
                        "{:?} rotation {:?} vs {:?}",
                        ta.target, ka.value, kb.value
                    ));
                }
            }
            for (ka, kb) in ta.translations.iter().zip(&tb.translations) {
                if ka
                    .value
                    .iter()
                    .zip(kb.value)
                    .any(|(x, y)| (x - y).abs() > trans_tol)
                {
                    return Err(format!(
                        "{:?} translation {:?} vs {:?}",
                        ta.target, ka.value, kb.value
                    ));
                }
            }
            for (ka, kb) in ta.scalars.iter().zip(&tb.scalars) {
                if (ka.value - kb.value).abs() > scalar_tol {
                    return Err(format!(
                        "{:?} scalar {} vs {}",
                        ta.target, ka.value, kb.value
                    ));
                }
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires extracted Starfield meshes (MODKIT_STARFIELD_MESH_ROOT)"]
    fn vanilla_af_decode_encode_round_trip() {
        use rayon::prelude::*;
        // Precision only scales translations; the same rig on both sides keeps the round trip exact.
        let rig = human_precision();
        let files = crate::starfield_anim::corpus_files("af");
        assert!(
            !files.is_empty(),
            "no .af files under the Starfield mesh root"
        );
        let outcomes: Vec<(String, Result<bool, String>)> = files
            .par_iter()
            .map(|path| {
                let data = source_vfs::read(path).unwrap();
                let outcome = decode_af(&data, &rig)
                    .map_err(|err| format!("decode: {err}"))
                    .and_then(|clip| {
                        let bytes = encode_af(&clip, &rig);
                        let again =
                            decode_af(&bytes, &rig).map_err(|err| format!("re-decode: {err}"))?;
                        assert_within_half_step(&clip, &again, &rig)?;
                        Ok(bytes == data)
                    });
                (path.display().to_string(), outcome)
            })
            .collect();
        let failures: Vec<_> = outcomes.iter().filter(|(_, o)| o.is_err()).collect();
        let identical = outcomes
            .iter()
            .filter(|(_, o)| matches!(o, Ok(true)))
            .count();
        println!(
            "af corpus: {} files, {} failed decode/round-trip, {identical} byte-identical re-encodes",
            files.len(),
            failures.len()
        );
        for (path, outcome) in failures.iter().take(10) {
            println!("  {path}: {outcome:?}");
        }
        assert!(failures.is_empty());
    }
}
