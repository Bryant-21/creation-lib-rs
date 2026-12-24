//! Starfield lip-sync blobs: `.ffxactor` (the curve table) and `.ffxanim` (one per voice line).
//!
//! Every blob starts with a 16-byte header: `__ff`, `x`, a format byte (0 or 1 in Starfield anims), a
//! platform byte (0), the blob type (1 actor, 2 bones, 3 anim), `u32` blob size and a `u32` checksum
//! of the body. Names are MurmurHash64A (seed `0x4EB23`) of the case-sensitive name ([`name_hash`]).
//!
//! Actor: `u64` actor hash, `u64` skeleton hash, `u16` curve count, 6 bytes `0xFF`, then per curve
//! `u64` name hash, `f32` min, `f32` max. The male and female actors share one curve table.
//!
//! Anim: `u64` anim hash, `u64` skeleton hash (the speaker's actor), `u32` key count, then 12-byte
//! keys: `f32` time (seconds, lead-in negative), `i16` value, `i16` slope in, `i16` slope out (all
//! /256, slopes per second), `u16` curve index into the actor table. Keys are grouped for streaming, not
//! by curve; each curve's keys are in time order. Curves are Hermite splines.

use std::collections::BTreeMap;

const MAGIC: &[u8; 5] = b"__ffx";
const HEADER: usize = 16;
const KIND_ACTOR: u8 = 1;
const KIND_ANIM: u8 = 3;
const SCALE: f32 = 1.0 / 256.0;

pub fn name_hash(name: &str) -> u64 {
    const M: u64 = 0xC6A4_A793_5BD1_E995;
    let bytes = name.as_bytes();
    let mut h = 0x4EB23 ^ (bytes.len() as u64).wrapping_mul(M);
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let mut k = u64::from_le_bytes(chunk.try_into().unwrap()).wrapping_mul(M);
        k ^= k >> 47;
        h = (h ^ k.wrapping_mul(M)).wrapping_mul(M);
    }
    let tail = chunks.remainder();
    if !tail.is_empty() {
        for (i, &b) in tail.iter().enumerate() {
            h ^= u64::from(b) << (8 * i);
        }
        h = h.wrapping_mul(M);
    }
    h ^= h >> 47;
    h = h.wrapping_mul(M);
    h ^ (h >> 47)
}

fn body(data: &[u8], kind: u8) -> Result<&[u8], String> {
    if data.len() < HEADER || &data[..5] != MAGIC {
        return Err("not an ffx blob".into());
    }
    if data[7] != kind {
        return Err(format!("ffx blob type {} (expected {kind})", data[7]));
    }
    let size = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
    if size != data.len() {
        return Err(format!("ffx blob declares {size} bytes, has {}", data.len()));
    }
    Ok(&data[HEADER..])
}

fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

pub struct Actor {
    pub skeleton: u64,
    pub curves: Vec<u64>,
}

impl Actor {
    pub fn parse(data: &[u8]) -> Result<Self, String> {
        let body = body(data, KIND_ACTOR)?;
        let count = body.get(16..18).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize).ok_or("truncated ffx actor")?;
        let table = body.get(24..24 + count * 16).ok_or("truncated ffx actor curve table")?;
        Ok(Self { skeleton: u64_at(body, 8), curves: table.chunks_exact(16).map(|row| u64_at(row, 0)).collect() })
    }

    pub fn curve(&self, name: &str) -> Option<u16> {
        let hash = name_hash(name);
        self.curves.iter().position(|&h| h == hash).map(|i| i as u16)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Key {
    pub time: f32,
    pub value: f32,
    pub slope_in: f32,
    pub slope_out: f32,
}

pub struct Anim {
    pub skeleton: u64,
    pub curves: BTreeMap<u16, Vec<Key>>,
}

impl Anim {
    pub fn parse(data: &[u8]) -> Result<Self, String> {
        let body = body(data, KIND_ANIM)?;
        let count = body.get(16..20).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize).ok_or("truncated ffx anim")?;
        let keys = &body[20.min(body.len())..];
        if keys.len() != count * 12 {
            return Err(format!("ffx anim has {} key bytes, header declares {count} keys", keys.len()));
        }
        let mut curves: BTreeMap<u16, Vec<Key>> = BTreeMap::new();
        for raw in keys.chunks_exact(12) {
            let half = |at: usize| f32::from(i16::from_le_bytes([raw[at], raw[at + 1]])) * SCALE;
            let key = Key { time: f32::from_le_bytes(raw[..4].try_into().unwrap()), value: half(4), slope_in: half(6), slope_out: half(8) };
            curves.entry(u16::from_le_bytes([raw[10], raw[11]])).or_default().push(key);
        }
        for keys in curves.values_mut() {
            keys.sort_by(|a, b| a.time.total_cmp(&b.time));
        }
        Ok(Self { skeleton: u64_at(body, 8), curves })
    }

    /// The blob. `id`: the anim hash, unique to the line. Slopes are clamped to what a key can hold.
    pub fn to_bytes(&self, id: u64) -> Vec<u8> {
        // A player reads ahead: each curve's first two keys, then each key once the one before it is passed.
        let mut keys: Vec<(f32, u16, usize, Key)> = Vec::new();
        for (curve, row) in &self.curves {
            keys.extend(row.iter().enumerate().map(|(i, key)| (if i < 2 { f32::NEG_INFINITY } else { row[i - 1].time }, *curve, i, *key)));
        }
        keys.sort_by(|a, b| a.0.total_cmp(&b.0).then((a.1, a.2).cmp(&(b.1, b.2))));
        let mut body = Vec::with_capacity(20 + keys.len() * 12);
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&self.skeleton.to_le_bytes());
        body.extend_from_slice(&(keys.len() as u32).to_le_bytes());
        for (_, curve, _, key) in keys {
            body.extend_from_slice(&key.time.to_le_bytes());
            for v in [key.value, key.slope_in, key.slope_out] {
                body.extend_from_slice(&((v / SCALE).round() as i16).to_le_bytes());
            }
            body.extend_from_slice(&curve.to_le_bytes());
        }
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&[0, 0, KIND_ANIM]);
        out.extend_from_slice(&((HEADER + body.len()) as u32).to_le_bytes());
        out.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    /// First and last key time over every curve; `None` for an anim without keys.
    pub fn time_range(&self) -> Option<(f32, f32)> {
        let mut keys = self.curves.values().flatten();
        let first = keys.next()?.time;
        Some(keys.fold((first, first), |(lo, hi), k| (lo.min(k.time), hi.max(k.time))))
    }

    /// Curve value at `time`: Hermite between keys, held before the first and after the last; 0 when
    /// the anim does not animate the curve.
    pub fn sample(&self, curve: u16, time: f32) -> f32 {
        let Some(keys) = self.curves.get(&curve) else { return 0.0 };
        let next = keys.partition_point(|k| k.time <= time);
        if next == 0 {
            return keys[0].value;
        }
        if next == keys.len() {
            return keys[next - 1].value;
        }
        let (a, b) = (keys[next - 1], keys[next]);
        let span = b.time - a.time;
        if span <= 0.0 {
            return b.value;
        }
        let t = (time - a.time) / span;
        let (t2, t3) = (t * t, t * t * t);
        (2.0 * t3 - 3.0 * t2 + 1.0) * a.value
            + (t3 - 2.0 * t2 + t) * span * a.slope_out
            + (-2.0 * t3 + 3.0 * t2) * b.value
            + (t3 - t2) * span * b.slope_in
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut out = b"__ffx\x00\x00".to_vec();
        out.push(kind);
        out.extend_from_slice(&((HEADER + body.len()) as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(body);
        out
    }

    fn anim_bytes(keys: &[(f32, i16, i16, i16, u16)]) -> Vec<u8> {
        let mut body = vec![0u8; 16];
        body.extend_from_slice(&(keys.len() as u32).to_le_bytes());
        for &(time, value, slope_in, slope_out, curve) in keys {
            body.extend_from_slice(&time.to_le_bytes());
            for v in [value, slope_in, slope_out] {
                body.extend_from_slice(&v.to_le_bytes());
            }
            body.extend_from_slice(&curve.to_le_bytes());
        }
        blob(KIND_ANIM, &body)
    }

    #[test]
    fn name_hash_matches_the_starfield_actor_table() {
        // Curve hashes from Starfield's male human actor (indices 25, 54, 109, 180).
        assert_eq!(name_hash("jawOpen"), 0xd501_b22d_1f0b_77b9);
        assert_eq!(name_hash("eyeClosedL"), 0xd3a5_7013_2fe2_dd42);
        assert_eq!(name_hash("lipPucker"), 0xba3f_95d0_bb4e_7b60);
        assert_eq!(name_hash("tongueOut"), 0x6e18_4878_0299_5bdb);
        assert_ne!(name_hash("jawopen"), name_hash("jawOpen"));
    }

    #[test]
    fn actor_curve_table_resolves_names() {
        let mut body = vec![0u8; 16];
        body[8..16].copy_from_slice(&7u64.to_le_bytes());
        body.extend_from_slice(&2u16.to_le_bytes());
        body.extend_from_slice(&[0xFF; 6]);
        for name in ["browLowererL", "jawOpen"] {
            body.extend_from_slice(&name_hash(name).to_le_bytes());
            body.extend_from_slice(&0f32.to_le_bytes());
            body.extend_from_slice(&1f32.to_le_bytes());
        }
        let actor = Actor::parse(&blob(KIND_ACTOR, &body)).unwrap();
        assert_eq!((actor.skeleton, actor.curve("jawOpen"), actor.curve("tongueOut")), (7, Some(1), None));
        assert!(Anim::parse(&blob(KIND_ACTOR, &body)).is_err());
    }

    #[test]
    fn anim_keys_group_by_curve_and_interpolate() {
        // Interleaved like the streaming order of real anims.
        let bytes = anim_bytes(&[(-0.4, 0, 0, 0, 3), (0.0, 0, 0, 0, 5), (0.5, 256, 0, 0, 3), (1.0, 128, 0, 0, 5)]);
        let anim = Anim::parse(&bytes).unwrap();
        assert_eq!(anim.curves.len(), 2);
        assert_eq!(anim.time_range(), Some((-0.4, 1.0)));
        assert_eq!(anim.sample(3, -1.0), 0.0);
        assert_eq!(anim.sample(3, 0.5), 1.0);
        assert!((anim.sample(3, 0.05) - 0.5).abs() < 1e-6, "flat tangents: Hermite midpoint is the mean");
        assert_eq!(anim.sample(5, 2.0), 0.5);
        assert_eq!(anim.sample(9, 0.3), 0.0);
        assert!(Anim::parse(&bytes[..bytes.len() - 1]).is_err());
    }

}
