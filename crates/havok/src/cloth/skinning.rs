/// Per-vertex `(bone_index, weight)` lists by inverse-distance weighting: the
/// nearest bones get 1/distance^falloff_power, normalized to sum to 1.
pub fn auto_skin_to_cloth_bones(
    vertex_positions: &[[f32; 4]],
    bone_positions: &[[f32; 4]],
    max_bones_per_vertex: usize,
    falloff_power: f32,
) -> Vec<Vec<(usize, f32)>> {
    if bone_positions.is_empty() || vertex_positions.is_empty() {
        return vertex_positions.iter().map(|_| Vec::new()).collect();
    }

    let n_bones = bone_positions.len();
    let max_per = max_bones_per_vertex.min(n_bones);

    vertex_positions
        .iter()
        .map(|vpos| {
            let mut dists: Vec<(f32, usize)> = bone_positions
                .iter()
                .enumerate()
                .map(|(bi, bpos)| {
                    let dx = vpos[0] - bpos[0];
                    let dy = vpos[1] - bpos[1];
                    let dz = vpos[2] - bpos[2];
                    let d = (dx * dx + dy * dy + dz * dz).sqrt();
                    (d, bi)
                })
                .collect();

            dists.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            let closest = &dists[..max_per];

            if closest[0].0 < 1e-10 {
                return vec![(closest[0].1, 1.0f32)];
            }

            let weights: Vec<(usize, f32)> = closest
                .iter()
                .map(|(d, bi)| {
                    let w = 1.0 / d.powf(falloff_power);
                    (*bi, w)
                })
                .collect();

            let total: f32 = weights.iter().map(|(_, w)| w).sum();
            if total > 0.0 {
                weights.into_iter().map(|(bi, w)| (bi, w / total)).collect()
            } else {
                Vec::new()
            }
        })
        .collect()
}

pub fn skin_weights_for_setup_mesh<'a>(
    vertex_positions: &[[f32; 4]],
    bone_positions: &[[f32; 4]],
    bone_names: &'a [String],
    max_bones_per_vertex: usize,
) -> (&'a [String], Vec<Vec<(usize, f32)>>) {
    let weights =
        auto_skin_to_cloth_bones(vertex_positions, bone_positions, max_bones_per_vertex, 2.0);
    (bone_names, weights)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_skin_weights_favor_nearest_bone_and_sum_to_one() {
        let bones = vec![[0.0f32, 0.0, 0.0, 0.0], [10.0, 0.0, 0.0, 0.0]];

        let exact = auto_skin_to_cloth_bones(&[[0.0, 0.0, 0.0, 0.0]], &bones, 4, 2.0);
        assert_eq!(exact[0], vec![(0, 1.0)]);

        let vertices: Vec<[f32; 4]> = (1..4).map(|i| [i as f32, 0.0, 0.0, 0.0]).collect();
        let weights = auto_skin_to_cloth_bones(&vertices, &bones, 2, 2.0);
        assert_eq!(weights.len(), 3);
        for (vi, vw) in weights.iter().enumerate() {
            assert_eq!(vw.len(), 2);
            let sum: f32 = vw.iter().map(|(_, w)| w).sum();
            assert!((sum - 1.0).abs() < 1e-5, "vertex {vi} weights sum to {sum}");
            let w = |bone| vw.iter().find(|(bi, _)| *bi == bone).unwrap().1;
            assert!(w(0) > w(1), "vertex {vi}: nearest bone must weigh more");
        }
    }
}
