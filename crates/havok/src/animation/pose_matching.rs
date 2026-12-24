/// Indexes named poses (each a quantized rotation fingerprint) for nearest-neighbor lookup, e.g. "find the get-up animation that ends in T-pose".
use crate::animation::pose::Pose;

#[derive(Debug, Clone)]
pub struct PoseFingerprint {
    pub quats: Vec<[u8; 4]>,
    pub root_displacement: [i16; 3],
}

impl PoseFingerprint {
    /// Quantizes each quaternion component to an i8 in [-127, 127] stored as u8 via bias, and the root translation to i16 millimeters.
    pub fn from_pose(pose: &mut Pose) -> Self {
        let n = pose.bone_count();
        let mut quats = Vec::with_capacity(n);
        for i in 0..n {
            let model = pose.model_at(i);
            let q = model.rotation;
            // Canonical hemisphere (w >= 0).
            let sign = if q[3] < 0.0 { -1.0 } else { 1.0 };
            let quantize = |v: f32| -> u8 {
                let v = (v * sign).clamp(-1.0, 1.0);
                ((v * 127.0) as i8 as u8).wrapping_add(128)
            };
            quats.push([
                quantize(q[0]),
                quantize(q[1]),
                quantize(q[2]),
                quantize(q[3]),
            ]);
        }
        let root = pose.model_at(0).translation;
        PoseFingerprint {
            quats,
            root_displacement: [
                (root[0] * 1000.0).round().clamp(-32768.0, 32767.0) as i16,
                (root[1] * 1000.0).round().clamp(-32768.0, 32767.0) as i16,
                (root[2] * 1000.0).round().clamp(-32768.0, 32767.0) as i16,
            ],
        }
    }

    /// L2-squared distance; the bone counts must match.
    pub fn distance_sq(&self, other: &PoseFingerprint) -> f64 {
        assert_eq!(self.quats.len(), other.quats.len(), "bone count mismatch");
        let mut sum = 0.0f64;
        for (a, b) in self.quats.iter().zip(other.quats.iter()) {
            for (av, bv) in a.iter().zip(b.iter()) {
                let d = (*av as f64) - (*bv as f64);
                sum += d * d;
            }
        }
        let rdx = (self.root_displacement[0] as f64) - (other.root_displacement[0] as f64);
        let rdy = (self.root_displacement[1] as f64) - (other.root_displacement[1] as f64);
        let rdz = (self.root_displacement[2] as f64) - (other.root_displacement[2] as f64);
        // Root displacement is weighted down to roughly match rotation units.
        sum + (rdx * rdx + rdy * rdy + rdz * rdz) * 1e-4
    }
}

#[derive(Debug, Default)]
pub struct PoseDatabase {
    entries: Vec<(String, PoseFingerprint)>,
}

impl PoseDatabase {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: impl Into<String>, fp: PoseFingerprint) {
        self.entries.push((name.into(), fp));
    }

    /// Returns the `k` closest `(name, distance_sq)` pairs, nearest first.
    pub fn query(&self, query: &PoseFingerprint, k: usize) -> Vec<(&str, f64)> {
        let mut scored: Vec<(&str, f64)> = self
            .entries
            .iter()
            .map(|(name, fp)| (name.as_str(), fp.distance_sq(query)))
            .collect();
        scored.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(k);
        scored
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
