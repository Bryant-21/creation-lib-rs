//! Headless skinning engine: SkinData, weight normalization/transfer, partitions, brushes. Float semantics mirror numpy 2
//! (weights are f32 arrays, scalars f64, reductions pairwise) so results are bit-reproducible.

pub mod brushes;
pub mod fbx_export;
pub mod importers;
pub(crate) mod nif_access;
pub mod nif_export;
pub mod normalization;
pub mod partitions;
pub mod reference_body;
pub mod shape_skin;
pub mod skeleton_profiles;
pub mod skin_data;
pub mod weight_transfer;

pub use normalization::normalize_weights;
pub use skin_data::{SegmentInfo, SkinData, SubSegmentInfo};
pub use weight_transfer::{TransferStats, transfer_weights};

pub type Weights = Vec<Vec<f32>>;
pub type BoneIndices = Vec<Vec<i32>>;

/// numpy `add.reduce` over a contiguous f64 slice (pairwise, 8-way unrolled block).
pub fn np_sum_f64(a: &[f64]) -> f64 {
    let n = a.len();
    if n < 8 {
        return a.iter().fold(0.0, |acc, v| acc + v);
    }
    if n <= 128 {
        let mut r = [a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]];
        let mut i = 8;
        while i < n - (n % 8) {
            for (j, rj) in r.iter_mut().enumerate() {
                *rj += a[i + j];
            }
            i += 8;
        }
        let mut res = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
        while i < n {
            res += a[i];
            i += 1;
        }
        return res;
    }
    let mut half = n / 2;
    half -= half % 8;
    np_sum_f64(&a[..half]) + np_sum_f64(&a[half..])
}

/// numpy `add.reduce` over a contiguous f32 slice.
pub fn np_sum_f32(a: &[f32]) -> f32 {
    let n = a.len();
    if n < 8 {
        return a.iter().fold(0.0, |acc, v| acc + v);
    }
    if n <= 128 {
        let mut r = [a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]];
        let mut i = 8;
        while i < n - (n % 8) {
            for (j, rj) in r.iter_mut().enumerate() {
                *rj += a[i + j];
            }
            i += 8;
        }
        let mut res = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
        while i < n {
            res += a[i];
            i += 1;
        }
        return res;
    }
    let mut half = n / 2;
    half -= half % 8;
    np_sum_f32(&a[..half]) + np_sum_f32(&a[half..])
}

/// Indices of the `k` nearest points to `q` as `(distance, index)`, ascending distance then index.
pub(crate) fn k_nearest(points: &[[f64; 3]], q: [f64; 3], k: usize) -> Vec<(f64, usize)> {
    let mut all: Vec<(f64, usize)> = points
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let d = [p[0] - q[0], p[1] - q[1], p[2] - q[2]];
            ((d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt(), i)
        })
        .collect();
    all.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    all.truncate(k.min(points.len()));
    all
}
