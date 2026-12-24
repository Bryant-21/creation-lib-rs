/// Implements `AnimatedReferenceFrame`, mirroring `hkaDefaultAnimatedReferenceFrame`: per-frame root displacement and rotation extracted from a baked clip.
/// When a clip carries one, the writer emits its `extractedMotion` data instead of `#null`.
use crate::animation::clip::AnimationClip;
use crate::animation::pose::{quat_normalize, vec3_sub};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceFrameType {
    /// Animated displacement and rotation (locomotion).
    Default,
    /// Driven by motion parameters (rare).
    Parametric,
}

/// A dense per-frame sample of where the root should be in model space.
#[derive(Debug, Clone)]
pub struct AnimatedReferenceFrame {
    pub frame_type: ReferenceFrameType,
    /// Seconds.
    pub duration: f32,
    /// Hz.
    pub frame_rate: f32,
    /// World-space translation of the root, per frame.
    pub displacements: Vec<[f32; 3]>,
    /// Quaternions, xyzw.
    pub rotations: Vec<[f32; 4]>,
}

impl AnimatedReferenceFrame {
    pub fn num_frames(&self) -> usize {
        self.displacements.len().max(self.rotations.len())
    }

    /// `t` in seconds, linear interpolation.
    pub fn displacement_at(&self, t: f32) -> [f32; 3] {
        if self.displacements.is_empty() {
            return [0.0, 0.0, 0.0];
        }
        let frame_f = (t * self.frame_rate).clamp(0.0, (self.displacements.len() - 1) as f32);
        let lo = frame_f as usize;
        let hi = (lo + 1).min(self.displacements.len() - 1);
        let frac = frame_f - lo as f32;
        let a = &self.displacements[lo];
        let b = &self.displacements[hi];
        [
            a[0] + frac * (b[0] - a[0]),
            a[1] + frac * (b[1] - a[1]),
            a[2] + frac * (b[2] - a[2]),
        ]
    }

    /// `t` in seconds, slerp.
    pub fn rotation_at(&self, t: f32) -> [f32; 4] {
        if self.rotations.is_empty() {
            return [0.0, 0.0, 0.0, 1.0];
        }
        let frame_f = (t * self.frame_rate).clamp(0.0, (self.rotations.len() - 1) as f32);
        let lo = frame_f as usize;
        let hi = (lo + 1).min(self.rotations.len() - 1);
        let frac = frame_f - lo as f32;
        quat_slerp(&self.rotations[lo], &self.rotations[hi], frac)
    }

    pub fn total_displacement(&self) -> [f32; 3] {
        if self.displacements.len() < 2 {
            return [0.0, 0.0, 0.0];
        }
        vec3_sub(self.displacements.last().unwrap(), &self.displacements[0])
    }

    /// Uses the clip's first channel when it is the root bone.
    pub fn extract_from_root_channel(clip: &AnimationClip) -> Option<AnimatedReferenceFrame> {
        let root_ch = clip.channels.first()?;
        if root_ch.translations.is_empty() || root_ch.rotations.is_empty() {
            return None;
        }
        let displacements = root_ch.translations.iter().map(|kf| kf.value).collect();
        let rotations = root_ch.rotations.iter().map(|kf| kf.value).collect();
        let frame_rate = if clip.native_fps > 0.0 {
            clip.native_fps
        } else {
            30.0
        };
        Some(AnimatedReferenceFrame {
            frame_type: ReferenceFrameType::Default,
            duration: clip.duration,
            frame_rate,
            displacements,
            rotations,
        })
    }
}

fn quat_slerp(a: &[f32; 4], b: &[f32; 4], t: f32) -> [f32; 4] {
    let mut dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
    let b_adj = if dot < 0.0 {
        dot = -dot;
        [-b[0], -b[1], -b[2], -b[3]]
    } else {
        *b
    };
    if dot > 0.9995 {
        return quat_normalize(&[
            a[0] + t * (b_adj[0] - a[0]),
            a[1] + t * (b_adj[1] - a[1]),
            a[2] + t * (b_adj[2] - a[2]),
            a[3] + t * (b_adj[3] - a[3]),
        ]);
    }
    let th0 = dot.acos();
    let th = th0 * t;
    let sin_th0 = th0.sin();
    let s0 = (th0 - th).sin() / sin_th0;
    let s1 = th.sin() / sin_th0;
    quat_normalize(&[
        s0 * a[0] + s1 * b_adj[0],
        s0 * a[1] + s1 * b_adj[1],
        s0 * a[2] + s1 * b_adj[2],
        s0 * a[3] + s1 * b_adj[3],
    ])
}
