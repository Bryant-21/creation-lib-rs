//! Measured sample particles -> FO4 emitter and modifier parameters.
//! FO4 (Gamebryo) variations are half-ranges: a value is `base + variation * symmetric_random()`.
//! Sizes: Starfield `Scale` is the sprite's width in metres; FO4's `Initial Radius` is half of it in units.

use super::{Emitter, METERS_TO_UNITS, Sample, Shape, Track};

const GRID: usize = 24;
const ISOTROPIC_COHERENCE: f32 = 0.3;
const MIN_ACCELERATION: f32 = 0.05;
const FULL_TURN: f32 = std::f32::consts::TAU;

#[derive(Debug, Clone)]
pub(crate) struct SimpleColor {
    pub colors: [[f32; 4]; 3],
    pub fade_in: f32,
    pub fade_out: f32,
    pub color2_at: f32,
}

#[derive(Debug, Clone)]
pub(crate) struct Rotation {
    pub speed: f32,
    pub speed_var: f32,
    pub angle: f32,
    pub angle_var: f32,
    pub random_sign: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Flipbook {
    pub start: f32,
    pub start_fudge: f32,
    pub end: f32,
    pub frame_count: f32,
}

#[derive(Debug, Clone)]
pub(crate) struct Fitted {
    pub name: String,
    pub material: String,
    pub world_space: bool,
    /// Units, the emitter node's translation (emitter position + shape centre).
    pub position: [f32; 3],
    pub start: f32,
    pub end: f32,
    pub birth_rate: f32,
    pub burst: Option<u32>,
    pub max_particles: u32,
    pub shape: Shape,
    /// Units: box width/height/depth, sphere radius, cylinder radius/height.
    pub dims: [f32; 3],
    pub speed: f32,
    pub speed_var: f32,
    pub declination: f32,
    pub declination_var: f32,
    pub planar: f32,
    pub planar_var: f32,
    pub life: f32,
    pub life_var: f32,
    pub radius: f32,
    pub radius_var: f32,
    pub scales: Vec<f32>,
    pub color: SimpleColor,
    /// HDR colour above 1 moves to the shader's base colour scale.
    pub brightness: f32,
    pub gravity: Option<([f32; 3], f32)>,
    pub rotation: Option<Rotation>,
    pub flipbook: Option<Flipbook>,
}

fn lifetime(t: &Track) -> f32 {
    t.samples.last().map_or(0.0, |s| s.t + super::DT)
}

fn mean(v: impl Iterator<Item = f32>) -> f32 {
    let (s, n) = v.fold((0.0, 0usize), |(s, n), x| (s + x, n + 1));
    if n == 0 { 0.0 } else { s / n as f32 }
}

fn half_range(v: impl Iterator<Item = f32>) -> f32 {
    let (lo, hi) = v.fold((f32::MAX, f32::MIN), |(lo, hi), x| (lo.min(x), hi.max(x)));
    if hi >= lo { (hi - lo) * 0.5 } else { 0.0 }
}

fn len(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

fn at(t: &Track, g: f32) -> &Sample {
    let i = ((g * (t.samples.len() - 1) as f32).round() as usize).min(t.samples.len() - 1);
    &t.samples[i]
}

/// `Err` when no sample particle lives or shows.
pub(crate) fn fit(e: &Emitter) -> Result<Fitted, String> {
    let tracks: Vec<&Track> = e.samples.iter().filter(|t| !t.samples.is_empty()).collect();
    if tracks.is_empty() {
        return Err("no particle lived".into());
    }
    let lives: Vec<f32> = tracks.iter().map(|t| lifetime(t)).collect();
    let life = mean(lives.iter().copied());
    if life <= 0.0 {
        return Err("no particle lived".into());
    }
    let grid: Vec<f32> = (0..GRID).map(|i| i as f32 / (GRID - 1) as f32).collect();
    let scale: Vec<f32> = grid.iter().map(|&g| mean(tracks.iter().map(|t| at(t, g).scale.abs()))).collect();
    let color: Vec<[f32; 4]> = grid.iter().map(|&g| [0, 1, 2, 3].map(|k| mean(tracks.iter().map(|t| at(t, g).color[k])))).collect();
    let peak_scale = scale.iter().copied().fold(0.0, f32::max);
    let peak_alpha = color.iter().map(|c| c[3]).fold(0.0, f32::max);
    if peak_scale <= 0.0 {
        return Err("zero size".into());
    }
    if peak_alpha <= 0.0 {
        return Err("fully transparent".into());
    }

    let fade_in = if color[0][3] >= 0.5 * peak_alpha { 0.0 } else { grid[color.iter().position(|c| c[3] >= 0.9 * peak_alpha).unwrap_or(0)] };
    let fade_out = if color[GRID - 1][3] >= 0.5 * peak_alpha { 1.0 } else { grid[color.iter().rposition(|c| c[3] >= 0.9 * peak_alpha).unwrap_or(GRID - 1)] };
    let mid = color.iter().enumerate().max_by(|a, b| a.1[3].total_cmp(&b.1[3])).map_or(GRID / 2, |(i, _)| i).clamp(1, GRID - 2);
    let brightness = color.iter().flat_map(|c| c[..3].iter().copied()).fold(1.0, f32::max);
    let tone = |c: [f32; 4]| [c[0] / brightness, c[1] / brightness, c[2] / brightness, peak_alpha.min(1.0)];
    let simple = SimpleColor { colors: [tone(color[0]), tone(color[mid]), tone(color[GRID - 1])], fade_in, fade_out, color2_at: grid[mid] };

    let starts: Vec<[f32; 3]> = tracks.iter().map(|t| t.samples[0].pos).collect();
    let center = [0, 1, 2].map(|k| mean(starts.iter().map(|p| p[k])));
    let extent = [0, 1, 2].map(|k| starts.iter().map(|p| (p[k] - center[k]).abs()).fold(0.0, f32::max) * METERS_TO_UNITS);
    let reach = starts.iter().map(|p| len([p[0] - center[0], p[1] - center[1], p[2] - center[2]])).fold(0.0, f32::max) * METERS_TO_UNITS;
    let dims = match e.shape {
        Shape::Box => extent.map(|x| x * 2.0),
        Shape::Sphere => [reach, 0.0, 0.0],
        Shape::Cylinder => [extent[0].max(extent[1]), extent[2] * 2.0, 0.0],
    };

    let v0: Vec<[f32; 3]> = tracks.iter().map(|t| t.samples[0].vel).collect();
    let speeds: Vec<f32> = v0.iter().map(|v| len(*v)).collect();
    let sum = [0, 1, 2].map(|k| v0.iter().map(|v| v[k]).sum::<f32>());
    let total: f32 = speeds.iter().sum();
    let (declination, declination_var, planar, planar_var) = if total <= 1.0e-6 || len(sum) / total < ISOTROPIC_COHERENCE {
        (0.0, std::f32::consts::PI, 0.0, std::f32::consts::PI)
    } else {
        let d = sum.map(|c| c / len(sum));
        let spread = v0
            .iter()
            .filter(|v| len(**v) > 1.0e-6)
            .map(|v| ((v[0] * d[0] + v[1] * d[1] + v[2] * d[2]) / len(*v)).clamp(-1.0, 1.0).acos())
            .fold(0.0, f32::max);
        let decl = d[2].clamp(-1.0, 1.0).acos();
        let planar_var = if decl <= spread || decl.sin() < 1.0e-3 { std::f32::consts::PI } else { (spread / decl.sin()).min(std::f32::consts::PI) };
        (decl, spread, d[1].atan2(d[0]), planar_var)
    };

    let accel: Vec<[f32; 3]> = tracks
        .iter()
        .filter(|t| t.samples.len() >= 3)
        .map(|t| {
            let (a, b) = (&t.samples[0], &t.samples[t.samples.len() - 1]);
            let dt = (b.t - a.t).max(super::DT);
            [0, 1, 2].map(|k| (b.vel[k] - a.vel[k]) / dt)
        })
        .collect();
    let a = [0, 1, 2].map(|k| mean(accel.iter().map(|v| v[k])));
    let gravity = (len(a) > MIN_ACCELERATION).then(|| (a.map(|c| c / len(a)), len(a) * METERS_TO_UNITS));

    let angles0: Vec<f32> = tracks.iter().map(|t| t.samples[0].angle).collect();
    let rates: Vec<f32> = tracks
        .iter()
        .filter(|t| t.samples.len() >= 2)
        .map(|t| {
            let (a, b) = (&t.samples[0], &t.samples[t.samples.len() - 1]);
            (b.angle - a.angle) / (b.t - a.t).max(super::DT)
        })
        .collect();
    // UpAngle is in radians unless it spans more than a few turns at birth.
    let to_rad = if angles0.iter().any(|a| a.abs() > 2.0 * FULL_TURN) { std::f32::consts::PI / 180.0 } else { 1.0 };
    let rotation = (angles0.iter().any(|a| *a != 0.0) || rates.iter().any(|r| *r != 0.0)).then(|| Rotation {
        speed: mean(rates.iter().map(|r| r.abs())) * to_rad,
        speed_var: half_range(rates.iter().map(|r| r.abs())) * to_rad,
        angle: mean(angles0.iter().copied()) * to_rad,
        angle_var: half_range(angles0.iter().copied()) * to_rad,
        random_sign: rates.iter().any(|r| *r > 0.0) && rates.iter().any(|r| *r < 0.0),
    });

    let tiles0: Vec<f32> = tracks.iter().map(|t| t.samples[0].tile).collect();
    let tile_max = tracks.iter().flat_map(|t| t.samples.iter().map(|s| s.tile)).fold(0.0, f32::max);
    let advanced = mean(tracks.iter().map(|t| t.samples[t.samples.len() - 1].tile - t.samples[0].tile));
    let start = tiles0.iter().copied().fold(f32::MAX, f32::min);
    let flipbook = (tile_max > 0.0).then(|| Flipbook {
        start,
        start_fudge: tiles0.iter().copied().fold(0.0, f32::max) - start,
        end: tile_max,
        frame_count: advanced.max(0.0) + 1.0,
    });

    let initial_scales: Vec<f32> = tracks.iter().map(|t| t.samples.iter().map(|s| s.scale.abs()).fold(0.0, f32::max)).collect();
    let radius_scale = 0.5 * METERS_TO_UNITS;
    let end = if e.end > e.start { e.end } else { f32::MAX };
    Ok(Fitted {
        name: e.name.clone(),
        material: e.material.clone(),
        world_space: e.world_space,
        position: [0, 1, 2].map(|k| (e.position[k] + center[k]) * METERS_TO_UNITS),
        start: e.start.max(0.0),
        end,
        birth_rate: e.spawn_rate,
        burst: e.burst,
        max_particles: e.max_particles,
        shape: e.shape,
        dims,
        speed: mean(speeds.iter().copied()) * METERS_TO_UNITS,
        speed_var: half_range(speeds.iter().copied()) * METERS_TO_UNITS,
        declination,
        declination_var,
        planar,
        planar_var,
        life,
        life_var: half_range(lives.iter().copied()),
        radius: peak_scale * radius_scale,
        radius_var: half_range(initial_scales.iter().copied()) * radius_scale,
        scales: scale.iter().map(|s| s / peak_scale).collect(),
        color: simple,
        brightness,
        gravity,
        rotation,
        flipbook,
    })
}
