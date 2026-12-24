use audio_native::dsp::{
    Randomness, add_early_reflections, db_to_linear, pitch_shift_resample_preserve_length,
    random_tone_color,
};

/// Pins every draw: integers to their lower bound, floats to their upper bound unless overridden.
struct Pinned {
    uniform: Box<dyn FnMut(f64, f64) -> f64>,
    random: f64,
    randrange: usize,
}

impl Pinned {
    fn new() -> Self {
        Self { uniform: Box::new(|_, high| high), random: 1.0, randrange: 0 }
    }
}

impl Randomness for Pinned {
    fn uniform(&mut self, low: f64, high: f64) -> f64 {
        (self.uniform)(low, high)
    }
    fn randint(&mut self, low: i64, _high: i64) -> i64 {
        low
    }
    fn randrange(&mut self, _stop: usize) -> usize {
        self.randrange
    }
    fn random(&mut self) -> f64 {
        self.random
    }
}

fn transient_input() -> Vec<f32> {
    let mut audio = vec![0f32; 4096];
    audio[0] = 1.0;
    for i in 0..199 {
        audio[1 + i] = 1.0 - i as f32 / 198.0;
    }
    audio
}

fn peak_and_index(audio: &[f32]) -> (f32, usize) {
    audio.iter().enumerate().fold((0.0, 0), |(p, pi), (i, &x)| if x.abs() > p { (x.abs(), i) } else { (p, pi) })
}

#[test]
fn early_reflections_adds_delayed_tap() {
    let mut audio = vec![0f32; 100];
    audio[0] = 1.0;
    let reflected = add_early_reflections(&audio, 1_000, &mut Pinned::new());
    assert_eq!(reflected.len(), 135);
    assert_eq!(reflected[0], 1.0);
    assert!((f64::from(reflected[6]) - db_to_linear(-12.0)).abs() < 1e-6);
}

#[test]
fn tone_color_preserves_shot_peak() {
    let mut audio = vec![0f32; 128];
    audio[0] = 0.75;
    for i in 0..31 {
        audio[1 + i] = 0.5 - 0.49 * i as f32 / 30.0;
    }
    let mut rng = Pinned::new();
    rng.uniform = Box::new(|low, high| if low == -0.75 && high == 0.75 { 0.0 } else { high });
    let colored = random_tone_color(&audio, 48_000, &mut rng).unwrap();
    let (peak, _) = peak_and_index(&colored);
    assert!((peak - 0.75).abs() < 1e-5);
}

#[test]
fn transient_safe_pitch_shift_avoids_peak_overshoot() {
    let audio = transient_input();
    for semitones in [-0.5, 0.5] {
        let shifted = pitch_shift_resample_preserve_length(&audio, semitones);
        let (peak, index) = peak_and_index(&shifted);
        assert!(peak <= 1.01);
        assert_eq!(index, 0);
    }
}
