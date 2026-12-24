use std::f64::consts::FRAC_PI_2;
use std::path::{Path, PathBuf};

use crate::dsp::{
    Randomness, add_early_reflections, choose_shot_variant, highpass_filter, linspace_from_zero,
    lowpass_filter, random_gain, random_pitch, random_tone_color, tilt_eq, trim_tail,
};
use crate::wav::{load_wav_mono_f32, write_wav_with_markers};

#[derive(Debug, Default)]
pub struct GenerateResult {
    pub files: Vec<PathBuf>,
    pub errors: Vec<String>,
}

pub type Progress<'a> = Option<&'a mut dyn FnMut(usize, usize, &str)>;
pub type CancelCheck<'a> = Option<&'a dyn Fn() -> bool>;

pub struct GunFireParams {
    pub rpms: Vec<u32>,
    pub shot_count: usize,
    pub tail_threshold: f64,
    pub pitch_variation: f64,
    pub gain_variation: f64,
    pub jitter_ms: i64,
    pub highpass_enabled: bool,
    pub tilt_amount: f64,
    pub base_reinforcement: bool,
    pub shot_variant_count: usize,
    pub early_reflections_enabled: bool,
    pub tone_color_enabled: bool,
}

impl Default for GunFireParams {
    fn default() -> Self {
        Self {
            rpms: Vec::new(),
            shot_count: 12,
            tail_threshold: -35.0,
            pitch_variation: 0.5,
            gain_variation: 2.0,
            jitter_ms: 8,
            highpass_enabled: true,
            tilt_amount: 0.0,
            base_reinforcement: false,
            shot_variant_count: 0,
            early_reflections_enabled: false,
            tone_color_enabled: false,
        }
    }
}

fn replace_ci(haystack: &str, needle: &str, with: &str) -> String {
    let lower = haystack.to_ascii_lowercase();
    let mut out = String::new();
    let mut last = 0;
    for (at, _) in lower.match_indices(needle) {
        out.push_str(&haystack[last..at]);
        out.push_str(with);
        last = at + needle.len();
    }
    out.push_str(&haystack[last..]);
    out
}

/// `weapon_single` becomes `weapon_<replacement>`; any other stem gets `_<replacement>` appended.
fn output_stem(source: &Path, replacement: &str) -> String {
    let stem = source.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if stem.to_ascii_lowercase().contains("single") {
        replace_ci(&stem, "single", replacement)
    } else {
        format!("{stem}_{replacement}")
    }
}

fn make_gun_shot_variant(
    audio: &[f32],
    sr: u32,
    p: &GunFireParams,
    rng: &mut impl Randomness,
) -> Result<Vec<f32>, String> {
    let mut shot = random_pitch(audio, p.pitch_variation, true, rng);
    shot = random_gain(&shot, p.gain_variation, rng);
    if p.highpass_enabled && rng.random() > 0.5 {
        shot = highpass_filter(&shot, rng.uniform(80.0, 200.0), f64::from(sr))?;
    }
    if p.tone_color_enabled {
        shot = random_tone_color(&shot, sr, rng)?;
    }
    if p.early_reflections_enabled {
        shot = add_early_reflections(&shot, sr, rng);
    }
    Ok(shot)
}

fn normalize_to_pcm(output: &mut [f64]) -> Vec<i16> {
    let max_val = output.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    if max_val > 0.0 {
        output.iter_mut().for_each(|x| *x /= max_val + 1e-8);
    }
    output.iter().map(|&x| (x * 32767.0) as i16).collect()
}

fn gun_fire_rpm(
    source: &Path,
    output_dir: &Path,
    rpm: u32,
    audio_len: usize,
    sr: u32,
    base_shot: &[f32],
    p: &GunFireParams,
    rng: &mut impl Randomness,
) -> Result<PathBuf, String> {
    if rpm == 0 {
        return Err("float division by zero".into());
    }
    let spacing = (60.0 / f64::from(rpm) * f64::from(sr)) as i64;
    let mut output = vec![0f64; (spacing * p.shot_count as i64) as usize + audio_len];
    let mut shot_markers: Vec<usize> = Vec::new();
    let pool = if p.shot_variant_count > 1 {
        (0..p.shot_variant_count)
            .map(|_| make_gun_shot_variant(base_shot, sr, p, rng))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };

    let (mut cursor, mut previous) = (0i64, None);
    for _ in 0..p.shot_count {
        let shot = if pool.is_empty() {
            make_gun_shot_variant(base_shot, sr, p, rng)?
        } else {
            let idx = choose_shot_variant(pool.len(), previous, rng);
            previous = Some(idx);
            pool[idx].clone()
        };
        let jitter = (rng.uniform(-(p.jitter_ms as f64), p.jitter_ms as f64) * f64::from(sr) / 1000.0) as i64;
        let placement = (cursor + jitter).max(0) as usize;
        let end = placement + shot.len();
        if end > output.len() {
            output.resize(end, 0.0);
        }
        for (slot, &x) in output[placement..end].iter_mut().zip(&shot) {
            *slot += f64::from(x);
        }
        shot_markers.push(placement);
        cursor += spacing;
    }

    let pcm = normalize_to_pcm(&mut output);
    let out_path = output_dir.join(format!("{}_{rpm}.wav", output_stem(source, "auto")));

    if shot_markers.len() >= 2 {
        let (loop_start, loop_end) = (shot_markers[1], *shot_markers.last().unwrap());
        let mut labels: std::collections::BTreeMap<usize, Vec<String>> = Default::default();
        for (i, &pos) in shot_markers.iter().enumerate() {
            labels.entry(pos).or_default().push(format!("SHOT_{}", i + 1));
        }
        labels.entry(loop_start).or_default().push("LOOP_START".into());
        labels.entry(loop_end).or_default().push("LOOP_END".into());
        let marker_defs: Vec<(u32, String)> = labels
            .into_iter()
            .map(|(pos, mut names)| {
                names.sort_by(|a, b| (!a.starts_with("SHOT"), a).cmp(&(!b.starts_with("SHOT"), b)));
                (pos as u32, names.join(" + "))
            })
            .collect();
        write_wav_with_markers(&out_path, &pcm, sr, &marker_defs, Some((loop_start as u32, loop_end as u32)))?;
    } else {
        write_wav_with_markers(&out_path, &pcm, sr, &[], None)?;
    }
    Ok(out_path)
}

pub fn generate_gun_fire(
    source_wav: &Path,
    output_dir: &Path,
    params: &GunFireParams,
    mut progress: Progress,
    cancel: CancelCheck,
    rng: &mut impl Randomness,
) -> Result<GenerateResult, String> {
    let (audio, sr) = load_wav_mono_f32(source_wav)?;
    let mut base_shot = trim_tail(&audio, params.tail_threshold).to_vec();
    if params.tilt_amount != 0.0 {
        base_shot = tilt_eq(&base_shot, params.tilt_amount);
    }
    if params.base_reinforcement {
        let low = lowpass_filter(&base_shot, 150.0, f64::from(sr))?;
        base_shot.iter_mut().zip(low).for_each(|(a, b)| *a += b);
    }

    let mut result = GenerateResult::default();
    for (i, &rpm) in params.rpms.iter().enumerate() {
        if cancel.is_some_and(|c| c()) {
            break;
        }
        match gun_fire_rpm(source_wav, output_dir, rpm, audio.len(), sr, &base_shot, params, rng) {
            Ok(path) => result.files.push(path),
            Err(e) => result.errors.push(format!("RPM {rpm}: {e}")),
        }
        if let Some(cb) = progress.as_mut() {
            cb(i + 1, params.rpms.len(), &format!("Generated RPM {rpm}"));
        }
    }
    Ok(result)
}

#[derive(Debug, Clone)]
pub struct LaserBeamParams {
    pub loop_duration: f64,
    pub pitch_variation: f64,
    pub gain_variation: f64,
    pub tail_threshold: f64,
    pub highpass_enabled: bool,
    pub highpass_cutoff: f64,
    pub tilt_amount: f64,
}

impl Default for LaserBeamParams {
    fn default() -> Self {
        Self {
            loop_duration: 2.0,
            pitch_variation: 0.3,
            gain_variation: 0.5,
            tail_threshold: -40.0,
            highpass_enabled: false,
            highpass_cutoff: 200.0,
            tilt_amount: 0.0,
        }
    }
}

fn clamped<T>(v: &[T], start: usize, end: usize) -> &[T] {
    let end = end.min(v.len());
    &v[start.min(end)..end]
}

fn ramp<T: Copy>(data: &mut [T], offset: usize, n: usize, weight: impl Fn(f64) -> f64, mul: impl Fn(T, f64) -> T) {
    for (slot, angle) in data[offset..offset + n].iter_mut().zip(linspace_from_zero(FRAC_PI_2, n)) {
        *slot = mul(*slot, weight(angle));
    }
}

fn fade_in<T: Copy>(data: &mut [T], n: usize, mul: impl Fn(T, f64) -> T) {
    ramp(data, 0, n, |a| a.sin().powi(2), mul);
}

fn fade_out<T: Copy>(data: &mut [T], n: usize, mul: impl Fn(T, f64) -> T) {
    let start = data.len() - n;
    ramp(data, start, n, |a| a.cos().powi(2), mul);
}

fn mul32(x: f32, w: f64) -> f32 {
    (f64::from(x) * w) as f32
}

fn mean_abs_and_std(seg: &[f32]) -> (f64, f64) {
    let abs: Vec<f64> = seg.iter().map(|x| f64::from(x.abs())).collect();
    let mean = abs.iter().sum::<f64>() / abs.len() as f64;
    let var = abs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / abs.len() as f64;
    (mean, var.sqrt())
}

pub fn generate_laser_beam(
    source_wav: &Path,
    output_dir: &Path,
    p: &LaserBeamParams,
    mut progress: Progress,
    cancel: CancelCheck,
    rng: &mut impl Randomness,
) -> GenerateResult {
    let mut result = GenerateResult::default();
    match laser_beam(source_wav, output_dir, p, &mut progress, cancel, rng) {
        Ok(Some(path)) => result.files.push(path),
        Ok(None) => {}
        Err(e) => result.errors.push(e),
    }
    result
}

fn laser_beam(
    source_wav: &Path,
    output_dir: &Path,
    p: &LaserBeamParams,
    progress: &mut Progress,
    cancel: CancelCheck,
    rng: &mut impl Randomness,
) -> Result<Option<PathBuf>, String> {
    let mut report = |current: usize, message: &str| {
        if let Some(cb) = progress.as_mut() {
            cb(current, 5, message);
        }
    };
    let (audio, sr) = load_wav_mono_f32(source_wav)?;
    let srf = f64::from(sr);
    report(1, "Loaded audio");

    let attack_samples = (0.1 * srf) as usize;
    let mut attack = clamped(&audio, 0, attack_samples).to_vec();
    let tail_samples = (0.4 * srf) as usize;
    let tail_start = audio.len().saturating_sub(tail_samples).max(attack_samples);
    let mut tail = clamped(&audio, tail_start, audio.len()).to_vec();
    let tail_fade_in = ((0.05 * srf) as usize).min(tail.len() / 4);
    if tail_fade_in > 0 {
        fade_in(&mut tail, tail_fade_in, mul32);
    }
    let body = clamped(&audio, attack_samples, tail_start);
    report(2, "Building loop");

    let loop_samples = (p.loop_duration * srf) as usize;
    let crossfade_len = (0.05 * srf) as usize;
    let segment_len = ((0.4 * srf) as usize).min(((0.2 * srf) as usize).max(body.len() / 2));

    let step = segment_len / 8;
    if step == 0 {
        return Err("range() arg 3 must not be zero".into());
    }
    let (mut best_start, mut best_variance) = (0usize, f64::INFINITY);
    for i in (0..body.len().saturating_sub(segment_len).max(1)).step_by(step) {
        let seg = &body[i..(i + segment_len).min(body.len())];
        if seg.len() < segment_len {
            continue;
        }
        let (mean, std) = mean_abs_and_std(seg);
        if std < best_variance && mean > 0.01 {
            best_variance = std;
            best_start = i;
        }
    }
    let mut base_segment = clamped(body, best_start, best_start + segment_len).to_vec();
    if base_segment.len() < segment_len {
        base_segment = clamped(body, 0, segment_len).to_vec();
    }
    report(3, "Layering variations");

    let mut loop_section = vec![0f64; loop_samples];
    let layer_count = 3;
    for layer in 0..layer_count {
        let mut cursor = layer * segment_len / layer_count;
        while cursor < loop_samples {
            if cancel.is_some_and(|c| c()) {
                return Ok(None);
            }
            let mut seg = base_segment.clone();
            if p.pitch_variation > 0.0 {
                seg = random_pitch(&seg, p.pitch_variation * 0.3, false, rng);
            }
            if p.gain_variation > 0.0 {
                seg = random_gain(&seg, p.gain_variation * 0.3, rng);
            }
            if p.highpass_enabled && rng.random() > 0.7 {
                seg = highpass_filter(&seg, rng.uniform(100.0, 300.0), srf)?;
            }
            if p.tilt_amount != 0.0 {
                seg = tilt_eq(&seg, p.tilt_amount * rng.uniform(0.5, 1.5));
            }
            let fade_len = crossfade_len.min(seg.len() / 4);
            if fade_len > 0 {
                fade_in(&mut seg, fade_len, mul32);
                fade_out(&mut seg, fade_len, mul32);
            }
            let end_pos = (cursor + seg.len()).min(loop_samples);
            for (slot, &x) in loop_section[cursor..end_pos].iter_mut().zip(&seg) {
                *slot += f64::from(x);
            }
            cursor += (segment_len as i64 - crossfade_len as i64).max(1) as usize;
        }
    }

    let rms = (loop_section.iter().map(|x| x * x).sum::<f64>() / loop_section.len() as f64).sqrt();
    if rms > 0.0 {
        loop_section.iter_mut().for_each(|x| *x *= 0.12 / rms);
    }

    let fade_len = (0.05 * srf) as usize;
    if loop_section.len() > fade_len * 2 {
        let head: Vec<f64> = loop_section[..fade_len].to_vec();
        let start = loop_section.len() - fade_len;
        let ramps = linspace_from_zero(FRAC_PI_2, fade_len);
        for (i, angle) in ramps.into_iter().enumerate() {
            loop_section[start + i] = loop_section[start + i] * angle.cos().powi(2) + head[i] * angle.sin().powi(2);
        }
    }
    report(4, "Assembling output");

    let mul64 = |x: f64, w: f64| x * w;
    let attack_fade = crossfade_len.min(attack.len()).min(loop_section.len());
    if attack_fade > 0 {
        fade_out(&mut attack, attack_fade, mul32);
        fade_in(&mut loop_section, attack_fade, mul64);
    }
    let tail_fade = crossfade_len.min(loop_section.len()).min(tail.len());
    if tail_fade > 0 {
        fade_out(&mut loop_section, tail_fade, mul64);
        fade_in(&mut tail, tail_fade, mul32);
    }

    let loop_start = attack.len();
    let loop_end = (attack.len() + loop_section.len()) as i64 - 1;
    let mut output: Vec<f64> = attack
        .iter()
        .map(|&x| f64::from(x))
        .chain(loop_section)
        .chain(tail.iter().map(|&x| f64::from(x)))
        .collect();
    let pcm = normalize_to_pcm(&mut output);

    let out_path = output_dir.join(format!("{}.wav", output_stem(source_wav, "beam")));
    let marker_defs = vec![(loop_start as u32, "LOOP_START".to_string()), (loop_end as u32, "LOOP_END".to_string())];
    write_wav_with_markers(&out_path, &pcm, sr, &marker_defs, Some((loop_start as u32, loop_end as u32)))?;
    report(5, "Done");
    Ok(Some(out_path))
}
