/// Emits footstep candidates at zero-crossings of per-frame ankle/heel world-space velocity, for sound tags on imported animations.

#[derive(Debug, Clone, PartialEq)]
pub struct FootstepEvent {
    pub time: f32,
    pub bone: String,
    /// Velocity magnitude at the event; lower is more planted.
    pub intensity: f32,
}

#[derive(Debug, Clone)]
pub struct FootstepParams {
    pub fps: f32,
    /// Units per second.
    pub velocity_threshold: f32,
    /// Half-size in frames; 0 disables smoothing.
    pub smoothing_half_window: usize,
}

impl Default for FootstepParams {
    fn default() -> Self {
        FootstepParams {
            fps: 60.0,
            velocity_threshold: 0.05,
            smoothing_half_window: 2,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BonePositionSequence {
    pub bone_name: String,
    pub positions: Vec<[f32; 3]>,
}

/// Per bone: velocity magnitude per frame, smoothed, then an event wherever it drops below `velocity_threshold` after a higher-velocity frame.
pub fn detect_footsteps(
    sequences: &[BonePositionSequence],
    params: &FootstepParams,
) -> Vec<FootstepEvent> {
    let dt = 1.0 / params.fps;
    let mut events = Vec::new();

    for seq in sequences {
        let n = seq.positions.len();
        if n < 2 {
            continue;
        }

        // Central differences, forward at frame 0, backward at the last frame.
        let vel_at = |i: usize| -> f32 {
            if i == 0 {
                let dx = seq.positions[1][0] - seq.positions[0][0];
                let dy = seq.positions[1][1] - seq.positions[0][1];
                let dz = seq.positions[1][2] - seq.positions[0][2];
                (dx * dx + dy * dy + dz * dz).sqrt() / dt
            } else {
                let dx = seq.positions[i][0] - seq.positions[i - 1][0];
                let dy = seq.positions[i][1] - seq.positions[i - 1][1];
                let dz = seq.positions[i][2] - seq.positions[i - 1][2];
                (dx * dx + dy * dy + dz * dz).sqrt() / dt
            }
        };
        let mut vels: Vec<f32> = (0..n).map(vel_at).collect();

        let hw = params.smoothing_half_window;
        if hw > 0 {
            let raw = vels.clone();
            for i in 0..n {
                let lo = i.saturating_sub(hw);
                let hi = (i + hw + 1).min(n);
                let sum: f32 = raw[lo..hi].iter().sum();
                vels[i] = sum / (hi - lo) as f32;
            }
        }

        let mut was_planted = false;
        for i in 0..n {
            let planted = vels[i] <= params.velocity_threshold;
            if planted && !was_planted {
                events.push(FootstepEvent {
                    time: i as f32 * dt,
                    bone: seq.bone_name.clone(),
                    intensity: vels[i],
                });
            }
            was_planted = planted;
        }
    }

    events.sort_by(|a, b| {
        a.time
            .partial_cmp(&b.time)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Planted at frames 0-5, moving 6-25, planted again 26-30.
    fn walk_cycle_positions() -> Vec<[f32; 3]> {
        (0..31)
            .map(|i| {
                if i < 6 {
                    [0.0, 0.0, 0.0]
                } else if i <= 25 {
                    [(i - 5) as f32 * 0.1, 0.0, 0.0]
                } else {
                    [2.0, 0.0, 0.0]
                }
            })
            .collect()
    }

    #[test]
    fn footstep_detection() {
        {
            let seq = BonePositionSequence {
                bone_name: "LeftAnkle".into(),
                positions: walk_cycle_positions(),
            };
            let params = FootstepParams {
                fps: 60.0,
                velocity_threshold: 0.1,
                smoothing_half_window: 0,
            };
            let events = detect_footsteps(&[seq], &params);
            assert!(!events.is_empty(), "expected at least one footstep event");
            assert!(events.iter().all(|e| e.bone == "LeftAnkle"));
        }
        {
            // Constant velocity has no zero-crossing.
            let positions: Vec<[f32; 3]> = (0..60).map(|i| [i as f32 * 1.0, 0.0, 0.0]).collect();
            let seq = BonePositionSequence {
                bone_name: "RightAnkle".into(),
                positions,
            };
            let params = FootstepParams {
                fps: 60.0,
                velocity_threshold: 0.05,
                smoothing_half_window: 0,
            };
            let events = detect_footsteps(&[seq], &params);
            assert!(
                events.is_empty(),
                "expected no events for constant-velocity motion"
            );
        }
        {
            // Left plants at frame 0 then moves, right moves then plants at frame 2. fps = 1 makes velocity the position difference.
            let left = BonePositionSequence {
                bone_name: "Left".into(),
                positions: vec![[0.0, 0.0, 0.0], [0.0, 0.0, 0.0], [1.0, 0.0, 0.0]],
            };
            let right = BonePositionSequence {
                bone_name: "Right".into(),
                positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 0.0, 0.0]],
            };
            let params = FootstepParams {
                fps: 1.0,
                velocity_threshold: 0.05,
                smoothing_half_window: 0,
            };
            let events = detect_footsteps(&[left, right], &params);
            let bones: Vec<&str> = events.iter().map(|e| e.bone.as_str()).collect();
            assert!(
                bones.contains(&"Left"),
                "expected Left event, got: {bones:?}"
            );
            assert!(
                bones.contains(&"Right"),
                "expected Right event, got: {bones:?}"
            );
        }
    }
}
