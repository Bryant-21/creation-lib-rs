use std::sync::{Arc, Mutex, OnceLock};

use ndarray::ArrayView1;
use rand::Rng;

/// The random draws the generators make, as a trait so tests can pin them.
pub trait Randomness {
    fn uniform(&mut self, low: f64, high: f64) -> f64;
    fn randint(&mut self, low: i64, high: i64) -> i64;
    fn randrange(&mut self, stop: usize) -> usize;
    fn random(&mut self) -> f64;
}

impl<R: Rng> Randomness for R {
    fn uniform(&mut self, low: f64, high: f64) -> f64 {
        if low == high { low } else { self.gen_range(low.min(high)..=low.max(high)) }
    }
    fn randint(&mut self, low: i64, high: i64) -> i64 {
        self.gen_range(low..=high)
    }
    fn randrange(&mut self, stop: usize) -> usize {
        self.gen_range(0..stop)
    }
    fn random(&mut self) -> f64 {
        self.r#gen::<f64>()
    }
}

pub fn db_to_linear(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

pub fn linspace_from_zero(stop: f64, n: usize) -> Vec<f64> {
    match n {
        0 => Vec::new(),
        1 => vec![0.0],
        _ => {
            let step = stop / (n - 1) as f64;
            let mut v: Vec<f64> = (0..n).map(|i| i as f64 * step).collect();
            v[n - 1] = stop;
            v
        }
    }
}

fn butter(data: &[f32], cutoff: f64, fs: f64, kind: &str) -> Result<Vec<f32>, String> {
    let nyquist = 0.5 * fs;
    if nyquist <= 0.0 {
        return Err("sampling rate must be positive".into());
    }
    let wide: Vec<f64> = data.iter().map(|&x| f64::from(x)).collect();
    let out = scientific_native::butter_lfilter(&wide, cutoff / nyquist, kind, 4)?;
    Ok(out.into_iter().map(|x| x as f32).collect())
}

pub fn highpass_filter(data: &[f32], cutoff: f64, fs: f64) -> Result<Vec<f32>, String> {
    butter(data, cutoff, fs, "highpass")
}

pub fn lowpass_filter(data: &[f32], cutoff: f64, fs: f64) -> Result<Vec<f32>, String> {
    butter(data, cutoff, fs, "lowpass")
}

/// amount > 0 brighter, < 0 bassier. The maths runs in float64; the result is narrowed back.
pub fn tilt_eq(audio: &[f32], amount: f64) -> Vec<f32> {
    let t = linspace_from_zero(2.0, audio.len());
    audio
        .iter()
        .zip(t)
        .map(|(&a, t)| (f64::from(a) * (1.0 + (t - 1.0) * amount * 0.1)) as f32)
        .collect()
}

pub fn trim_tail(audio: &[f32], threshold_db: f64) -> &[f32] {
    let cutoff = (1..audio.len())
        .rev()
        .find(|&i| 20.0 * (f64::from(audio[i].abs()) + 1e-8).log10() > threshold_db)
        .unwrap_or(audio.len());
    &audio[..cutoff]
}

pub fn pitch_shift_resample_preserve_length(audio: &[f32], semitones: f64) -> Vec<f32> {
    let target_len = audio.len();
    if semitones == 0.0 || target_len == 0 {
        return audio.to_vec();
    }
    let ratio = 2f64.powf(semitones / 12.0);
    let shifted_len = ((target_len as f64 / ratio).round_ties_even() as usize).max(1);
    let positions = linspace_from_zero((target_len - 1) as f64, shifted_len);
    let mut output = vec![0f32; target_len];
    for (slot, pos) in output.iter_mut().zip(positions) {
        let x = f64::from(pos as f32);
        let j = (x.floor() as usize).min(target_len.saturating_sub(2));
        *slot = if target_len == 1 || x >= (target_len - 1) as f64 {
            audio[target_len - 1]
        } else {
            let (a, b) = (f64::from(audio[j]), f64::from(audio[j + 1]));
            ((b - a) * (x - j as f64) + a) as f32
        };
    }
    output
}

pub fn random_pitch(
    audio: &[f32],
    pitch_variation: f64,
    transient_safe: bool,
    rng: &mut impl Randomness,
) -> Vec<f32> {
    if pitch_variation <= 0.0 {
        return audio.to_vec();
    }
    let semitone = rng.uniform(-pitch_variation, pitch_variation);
    if transient_safe {
        return pitch_shift_resample_preserve_length(audio, semitone);
    }
    crate::pitch_shift::pitch_shift(ArrayView1::from(audio), semitone as f32).to_vec()
}

pub fn random_gain(audio: &[f32], gain_variation_db: f64, rng: &mut impl Randomness) -> Vec<f32> {
    if gain_variation_db <= 0.0 {
        return audio.to_vec();
    }
    let gain = db_to_linear(rng.uniform(-gain_variation_db, gain_variation_db)) as f32;
    audio.iter().map(|&x| x * gain).collect()
}

fn peak(audio: &[f32]) -> f32 {
    audio.iter().fold(0.0, |m, &x| m.max(x.abs()))
}

pub fn match_peak_level(audio: Vec<f32>, reference: &[f32]) -> Vec<f32> {
    let (audio_peak, reference_peak) = (peak(&audio), peak(reference));
    if audio_peak <= 1e-8 || reference_peak <= 1e-8 {
        return audio;
    }
    let gain = reference_peak / audio_peak;
    audio.into_iter().map(|x| x * gain).collect()
}

pub fn add_early_reflections(audio: &[f32], sr: u32, rng: &mut impl Randomness) -> Vec<f32> {
    let tap_count = rng.randint(1, 3);
    let min_delay = ((0.006 * f64::from(sr)) as i64).max(1);
    let max_delay = ((0.035 * f64::from(sr)) as i64).max(min_delay);
    let mut output = vec![0f32; audio.len() + max_delay as usize];
    output[..audio.len()].copy_from_slice(audio);
    for _ in 0..tap_count {
        let delay = rng.randint(min_delay, max_delay) as usize;
        let gain = db_to_linear(rng.uniform(-24.0, -12.0)) as f32;
        for (i, &x) in audio.iter().enumerate() {
            output[delay + i] += x * gain;
        }
    }
    output
}

pub fn random_tone_color(audio: &[f32], sr: u32, rng: &mut impl Randomness) -> Result<Vec<f32>, String> {
    let mut colored = tilt_eq(audio, rng.uniform(-0.75, 0.75));
    if rng.random() > 0.5 {
        let max_cutoff = 11_000f64.min(f64::from(sr) * 0.475);
        let min_cutoff = 5_000f64.min(max_cutoff);
        if min_cutoff < max_cutoff {
            colored = lowpass_filter(&colored, rng.uniform(min_cutoff, max_cutoff), f64::from(sr))?;
        }
    }
    Ok(match_peak_level(colored, audio))
}

/// Index into a pool of `variant_count`, never the same as `previous`.
pub fn choose_shot_variant(variant_count: usize, previous: Option<usize>, rng: &mut impl Randomness) -> usize {
    if variant_count <= 1 {
        return 0;
    }
    let idx = rng.randrange(variant_count - 1);
    match previous {
        Some(p) if idx >= p => idx + 1,
        _ => idx,
    }
}

/// Band-limited resample (Hann-windowed sinc, 16 zero crossings), e.g. voice audio to 16 kHz for lip sync.
pub fn resample(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if from_rate == to_rate || input.is_empty() {
        return input.to_vec();
    }
    let kernel = Kernel::new(from_rate, to_rate);
    (0..kernel.output_len(input)).map(|n| kernel.direct(input, n)).collect()
}

const ZERO_CROSSINGS: f64 = 16.0;
const MEMO_CHUNK: usize = 8192;
const MEMO_SECONDS: usize = 10;

struct Kernel {
    ratio: f64,
    cutoff: f64,
    reach: f64,
}

impl Kernel {
    fn new(from_rate: u32, to_rate: u32) -> Self {
        let ratio = f64::from(to_rate) / f64::from(from_rate);
        let cutoff = ratio.min(1.0) * 0.95;
        Self { ratio, cutoff, reach: ZERO_CROSSINGS / cutoff }
    }

    fn output_len(&self, input: &[f32]) -> usize {
        (input.len() as f64 * self.ratio).round() as usize
    }

    fn span(&self, n: usize) -> (f64, usize, usize) {
        let center = n as f64 / self.ratio;
        (center, (center - self.reach).ceil().max(0.0) as usize, (center + self.reach).floor() as usize)
    }

    fn tap(&self, k: usize, center: f64) -> (f64, f64) {
        let x = (k as f64 - center) * self.cutoff;
        let sinc = if x == 0.0 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
        (sinc, 0.5 + 0.5 * (std::f64::consts::PI * x / ZERO_CROSSINGS).cos())
    }

    fn sum(&self, input: &[f32], taps: impl Iterator<Item = (f64, f64)>) -> f32 {
        input.iter().zip(taps).map(|(&v, (sinc, window))| f64::from(v) * self.cutoff * sinc * window).sum::<f64>() as f32
    }

    fn direct(&self, input: &[f32], n: usize) -> f32 {
        let (center, first, last) = self.span(n);
        let last = last.min(input.len() - 1);
        self.sum(input.get(first..=last).unwrap_or_default(), (first..=last).map(|k| self.tap(k, center)))
    }
}

struct TapChunk {
    starts: Vec<usize>,
    taps: Vec<(f64, f64)>,
}

/// The taps of a power-of-two ratio (22.05 -> 44.1 kHz, 44.1 -> 22.05 kHz): output centres fall on exact
/// binary fractions, so `k - centre` (hence every tap) repeats every `period` outputs, shifted by whole
/// input samples. One reference row per phase, taken where no tap is clamped at sample 0.
struct PeriodicTaps {
    period: usize,
    rows: Vec<Vec<(f64, f64)>>,
}

impl PeriodicTaps {
    fn new(kernel: &Kernel, from_rate: u32, to_rate: u32) -> Option<Self> {
        let period = if to_rate % from_rate == 0 && (to_rate / from_rate).is_power_of_two() {
            (to_rate / from_rate) as usize
        } else if from_rate % to_rate == 0 && (from_rate / to_rate).is_power_of_two() {
            1
        } else {
            return None;
        };
        let base = period * (2 + kernel.reach.ceil() as usize);
        let rows = (base..base + period)
            .map(|n| {
                let (center, first, last) = kernel.span(n);
                (first..=last).map(|k| kernel.tap(k, center)).collect()
            })
            .collect();
        Some(Self { period, rows })
    }

    fn row(&self, kernel: &Kernel, n: usize) -> (usize, &[(f64, f64)]) {
        let center = n as f64 / kernel.ratio;
        let lowest = (center - kernel.reach).ceil();
        let first = lowest.max(0.0) as usize;
        let skip = (first as f64 - lowest) as usize;
        (first, self.rows[n % self.period].get(skip..).unwrap_or_default())
    }
}

struct MemoKernel {
    rates: (u32, u32),
    kernel: Kernel,
    periodic: Option<PeriodicTaps>,
    chunks: Vec<OnceLock<TapChunk>>,
}

impl MemoKernel {
    fn chunk(&self, index: usize) -> &TapChunk {
        self.chunks[index].get_or_init(|| {
            let mut chunk = TapChunk { starts: vec![0], taps: Vec::new() };
            for n in index * MEMO_CHUNK..(index + 1) * MEMO_CHUNK {
                let (center, first, last) = self.kernel.span(n);
                chunk.taps.extend((first..=last).map(|k| self.kernel.tap(k, center)));
                chunk.starts.push(chunk.taps.len());
            }
            chunk
        })
    }
}

/// [`resample`] with its sinc/window taps computed once per rate pair and shared by every signal resampled through
/// it; same output bits. Scope it to one batch job: it holds up to `MEMO_SECONDS` of taps (~0.25 GB at 44.1 kHz) per
/// rate pair, except a power-of-two ratio, which holds one row per phase ([`PeriodicTaps`]).
#[derive(Default)]
pub struct ResampleMemo {
    kernels: Mutex<Vec<Arc<MemoKernel>>>,
}

impl ResampleMemo {
    fn kernel(&self, from_rate: u32, to_rate: u32) -> Arc<MemoKernel> {
        let mut kernels = self.kernels.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(kernel) = kernels.iter().find(|k| k.rates == (from_rate, to_rate)) {
            return kernel.clone();
        }
        let geometry = Kernel::new(from_rate, to_rate);
        let periodic = PeriodicTaps::new(&geometry, from_rate, to_rate);
        let chunks = if periodic.is_some() { 0 } else { (MEMO_SECONDS * to_rate as usize).div_ceil(MEMO_CHUNK) };
        let kernel = Arc::new(MemoKernel { rates: (from_rate, to_rate), kernel: geometry, periodic, chunks: (0..chunks).map(|_| OnceLock::new()).collect() });
        kernels.push(kernel.clone());
        kernel
    }

    pub fn resample(&self, input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
        if from_rate == to_rate || input.is_empty() {
            return input.to_vec();
        }
        let memo = self.kernel(from_rate, to_rate);
        let kernel = &memo.kernel;
        (0..kernel.output_len(input))
            .map(|n| {
                if let Some(periodic) = &memo.periodic {
                    let (first, taps) = periodic.row(kernel, n);
                    let last = kernel.span(n).2.min(input.len() - 1);
                    return kernel.sum(input.get(first..=last).unwrap_or_default(), taps.iter().copied());
                }
                if n / MEMO_CHUNK >= memo.chunks.len() {
                    return kernel.direct(input, n);
                }
                let chunk = memo.chunk(n / MEMO_CHUNK);
                let row = n % MEMO_CHUNK;
                let (_, first, last) = kernel.span(n);
                let last = last.min(input.len() - 1);
                let taps = &chunk.taps[chunk.starts[row]..chunk.starts[row + 1]];
                kernel.sum(input.get(first..=last).unwrap_or_default(), taps.iter().copied())
            })
            .collect()
    }
}

#[cfg(test)]
mod resample_tests {
    use super::{resample, ResampleMemo, MEMO_CHUNK};

    #[test]
    fn memo_matches_direct_bit_for_bit() {
        let mut seed = 99u32;
        let mut noise = |len: usize| -> Vec<f32> {
            (0..len)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    (seed >> 16) as f32 / 32768.0 - 1.0
                })
                .collect()
        };
        let memo = ResampleMemo::default();
        for (from, to) in [(24_000, 44_100), (22_050, 44_100), (11_025, 44_100), (44_100, 22_050), (48_000, 44_100), (44_100, 16_000)] {
            for len in [1, 7, 33, MEMO_CHUNK + 5, 3 * MEMO_CHUNK, 11 * from as usize] {
                let input = noise(len);
                let bits = |v: Vec<f32>| v.into_iter().map(f32::to_bits).collect::<Vec<_>>();
                assert_eq!(bits(memo.resample(&input, from, to)), bits(resample(&input, from, to)), "{from}->{to} len {len}");
            }
        }
    }

    #[test]
    fn keeps_a_passband_tone_and_length() {
        let tone = |rate: u32, len: usize| (0..len).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin()).collect::<Vec<_>>();
        let out = resample(&tone(44_100, 44_100), 44_100, 16_000);
        assert_eq!(out.len(), 16_000);
        let expected = tone(16_000, 16_000);
        let worst = out[200..15_800].iter().zip(&expected[200..15_800]).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
        assert!(worst < 0.02, "max error {worst}");
    }

}
