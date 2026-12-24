use std::collections::HashSet;

use super::{BoneIndices, Weights};

fn clip01(w: f64) -> f64 {
    w.clamp(0.0, 1.0)
}

fn by_weight_desc(v: &mut [(i32, f64)]) {
    v.sort_by(|a, b| b.1.total_cmp(&a.1));
}

/// Keep the top `max_bones` influences per vertex (locked bones never pruned) and normalize.
/// Returns `(weights, bone_indices, modified_count)` shaped `(N, max_bones)`.
pub fn normalize_weights(
    weights: &[Vec<f32>],
    bone_indices: &[Vec<i32>],
    max_bones: usize,
    locked_bones: &HashSet<i32>,
) -> (Weights, BoneIndices, usize) {
    let n_verts = weights.len();
    let mut out_w = vec![vec![0.0f32; max_bones]; n_verts];
    let mut out_bi = vec![vec![0i32; max_bones]; n_verts];
    let mut modified = 0;

    for i in 0..n_verts {
        let k = weights[i].len();
        let mut merged: Vec<(i32, f64)> = Vec::new();
        let mut n_influences = 0;
        for j in 0..k {
            let w = f64::from(weights[i][j]);
            let bi = bone_indices[i][j];
            if w > 0.0 {
                n_influences += 1;
                match merged.iter_mut().find(|(b, _)| *b == bi) {
                    Some(e) => e.1 += w,
                    None => merged.push((bi, w)),
                }
            }
        }
        if n_influences == 0 {
            continue;
        }

        let mut locked_inf: Vec<(i32, f64)> = Vec::new();
        let mut unlocked_inf: Vec<(i32, f64)> = Vec::new();
        for &(bi, w) in &merged {
            if locked_bones.contains(&bi) {
                locked_inf.push((bi, clip01(w)));
            } else {
                unlocked_inf.push((bi, clip01(w)));
            }
        }
        by_weight_desc(&mut locked_inf);
        by_weight_desc(&mut unlocked_inf);

        let mut kept: Vec<(i32, f64)> = if locked_inf.len() >= max_bones {
            locked_inf[..max_bones].to_vec()
        } else {
            let remaining = max_bones - locked_inf.len();
            let mut unlocked_kept: Vec<(i32, f64)> = unlocked_inf.into_iter().take(remaining).collect();
            let locked_total = locked_inf.iter().fold(0.0, |a, (_, w)| a + w);
            let avail = (1.0 - locked_total).max(0.0);
            let unlocked_total = unlocked_kept.iter().fold(0.0, |a, (_, w)| a + w);
            if unlocked_total > 0.0 {
                for e in &mut unlocked_kept {
                    e.1 = clip01((e.1 / unlocked_total) * avail);
                }
            }
            locked_inf.into_iter().chain(unlocked_kept).collect()
        };

        let orig: Vec<(i32, u64)> = (0..k.min(max_bones))
            .filter(|&j| weights[i][j] > 0.0)
            .map(|j| (bone_indices[i][j], f64::from(weights[i][j]).to_bits()))
            .collect();

        if locked_bones.is_empty() {
            let total = kept.iter().fold(0.0, |a, (_, w)| a + w);
            if total > 0.0 {
                for e in &mut kept {
                    e.1 = clip01(e.1 / total);
                }
            } else {
                for e in &mut kept {
                    e.1 = 0.0;
                }
            }
        }
        by_weight_desc(&mut kept);

        for (j, &(bi, w)) in kept.iter().enumerate() {
            out_bi[i][j] = bi;
            out_w[i][j] = w as f32;
        }

        let orig_set: HashSet<(i32, u64)> = orig.into_iter().collect();
        let new_set: HashSet<(i32, u64)> = kept.iter().map(|&(b, w)| (b, w.to_bits())).collect();
        if orig_set != new_set || n_influences != kept.len() {
            modified += 1;
        }
    }
    (out_w, out_bi, modified)
}
