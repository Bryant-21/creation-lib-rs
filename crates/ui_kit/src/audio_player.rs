use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use dear_app::imgui::{NumericFormat, StyleColor, Ui};

const ICON_PLAY: &str = "\u{f04b}";
const ICON_PAUSE: &str = "\u{f04c}";
const ICON_STOP: &str = "\u{f04d}";
const DECODE_RATE: u32 = 44_100;

pub fn format_time(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

pub fn seek_frame(pos: f64, frames: usize) -> usize {
    ((pos.clamp(0.0, 1.0) * frames as f64) as usize).min(frames)
}

fn resample(samples: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || samples.len() < 2 {
        return samples.to_vec();
    }
    let len = (samples.len() as u64 * u64::from(to) / u64::from(from)).max(1) as usize;
    let step = f64::from(from) / f64::from(to);
    (0..len)
        .map(|i| {
            let x = i as f64 * step;
            let (j, t) = (x as usize, (x.fract()) as f32);
            let a = samples[j.min(samples.len() - 1)];
            let b = samples[(j + 1).min(samples.len() - 1)];
            a + (b - a) * t
        })
        .collect()
}

struct Playback {
    _stream: cpal::Stream,
    cursor: Arc<AtomicUsize>,
    frames: usize,
}

pub struct InlineAudioPlayer {
    loaded_file: String,
    display_name: String,
    samples: Option<Arc<Vec<f32>>>,
    sample_rate: u32,
    duration: f64,
    play_pos: f64,
    volume: Arc<AtomicU32>,
    error: String,
    devices: Vec<String>,
    device_handles: Vec<Option<cpal::Device>>,
    device_idx: usize,
    playback: Option<Playback>,
}

impl Default for InlineAudioPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl InlineAudioPlayer {
    pub fn new() -> Self {
        let mut player = Self::empty();
        player.enumerate_devices();
        player
    }

    fn enumerate_devices(&mut self) {
        match cpal::default_host().output_devices() {
            Ok(devices) => {
                for device in devices {
                    self.devices.push(device.to_string());
                    self.device_handles.push(Some(device));
                }
            }
            Err(err) => log::error!(target: "creation_lib.ui.widgets.audio_player", "Could not enumerate audio devices: {err}"),
        }
        if self.devices.is_empty() {
            self.devices = vec!["Default".to_owned()];
            self.device_handles = vec![None];
        }
    }

    pub fn is_playing(&self) -> bool {
        self.playback.is_some()
    }

    pub fn has_audio(&self) -> bool {
        self.samples.is_some() && self.duration > 0.0
    }

    pub fn loaded_file(&self) -> &str {
        &self.loaded_file
    }

    pub fn position(&self) -> f64 {
        self.play_pos
    }

    pub fn duration(&self) -> f64 {
        self.duration
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn samples(&self) -> Option<&[f32]> {
        self.samples.as_deref().map(Vec::as_slice)
    }

    pub fn error(&self) -> &str {
        &self.error
    }

    /// 0..1 gain; applies to the playing stream at once.
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    pub fn set_volume(&self, volume: f32) {
        self.volume.store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn devices(&self) -> &[String] {
        &self.devices
    }

    pub fn device_index(&self) -> usize {
        self.device_idx
    }

    /// Takes effect from the next play.
    pub fn select_device(&mut self, index: usize) {
        self.device_idx = index.min(self.devices.len().saturating_sub(1));
    }

    pub fn clear(&mut self) {
        self.stop();
        self.loaded_file.clear();
        self.display_name.clear();
        self.samples = None;
        self.sample_rate = DECODE_RATE;
        self.duration = 0.0;
        self.error.clear();
    }

    fn empty() -> Self {
        Self {
            loaded_file: String::new(),
            display_name: String::new(),
            samples: None,
            sample_rate: DECODE_RATE,
            duration: 0.0,
            play_pos: 0.0,
            volume: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            error: String::new(),
            devices: Vec::new(),
            device_handles: Vec::new(),
            device_idx: 0,
            playback: None,
        }
    }

    /// A playback error that keeps the loaded audio (unlike [`Self::set_error`]).
    pub fn report_error(&mut self, message: &str) {
        self.error = message.to_owned();
    }

    pub fn set_error(&mut self, message: &str) {
        self.clear();
        self.error = message.to_owned();
    }

    pub fn load_file(&mut self, path: &Path, display_name: &str) -> Result<(), String> {
        self.stop();
        let audio = audio_native::decode::decode_audio_file(path)?;
        self.load_samples(audio.mono(), audio.sample_rate, &path.to_string_lossy(), display_name);
        Ok(())
    }

    /// Mono samples already decoded by the caller.
    pub fn load_samples(&mut self, samples: Vec<f32>, sample_rate: u32, file: &str, display_name: &str) {
        self.stop();
        self.duration = samples.len() as f64 / f64::from(sample_rate);
        self.samples = Some(Arc::new(samples));
        self.sample_rate = sample_rate;
        self.loaded_file = file.to_owned();
        self.display_name = if display_name.is_empty() {
            Path::new(file).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        } else {
            display_name.to_owned()
        };
        self.play_pos = 0.0;
        self.error.clear();
    }

    pub fn play(&mut self, from_pos: Option<f64>) -> Result<(), String> {
        let Some(samples) = self.samples.clone() else { return Ok(()) };
        self.playback = None;
        if let Some(pos) = from_pos {
            self.play_pos = pos.clamp(0.0, 1.0);
        }
        self.playback = Some(self.open_stream(&samples).map_err(|e| format!("Audio playback failed: {e}"))?);
        Ok(())
    }

    fn open_stream(&mut self, samples: &[f32]) -> Result<Playback, String> {
        let device = match self.device_handles.get(self.device_idx).cloned().flatten() {
            Some(device) => device,
            None => cpal::default_host().default_output_device().ok_or("no audio output device")?,
        };
        let supported = device.default_output_config().map_err(|e| e.to_string())?;
        if supported.sample_format() != cpal::SampleFormat::F32 {
            return Err(format!("unsupported output sample format {}", supported.sample_format()));
        }
        let config: cpal::StreamConfig = supported.into();
        let data = Arc::new(resample(samples, self.sample_rate, config.sample_rate));
        let frames = data.len();
        let mut start = seek_frame(self.play_pos, frames);
        if start >= frames {
            self.play_pos = 0.0;
            start = 0;
        }
        let cursor = Arc::new(AtomicUsize::new(start));
        let (callback_cursor, volume) = (cursor.clone(), self.volume.clone());
        let channels = usize::from(config.channels);
        let stream = device
            .build_output_stream(
                config,
                move |out: &mut [f32], _| {
                    let gain = f32::from_bits(volume.load(Ordering::Relaxed));
                    let mut i = callback_cursor.load(Ordering::Relaxed);
                    for frame in out.chunks_mut(channels) {
                        frame.fill(data.get(i).map_or(0.0, |s| s * gain));
                        i = (i + 1).min(frames);
                    }
                    callback_cursor.store(i, Ordering::Relaxed);
                },
                |err| log::error!(target: "creation_lib.ui.widgets.audio_player", "Audio output error: {err}"),
                None,
            )
            .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;
        Ok(Playback { _stream: stream, cursor, frames })
    }

    pub fn pause(&mut self) {
        self.update();
        self.playback = None;
    }

    pub fn stop(&mut self) {
        self.playback = None;
        self.play_pos = 0.0;
    }

    pub fn seek(&mut self, pos: f64) -> Result<(), String> {
        self.play_pos = pos.clamp(0.0, 1.0);
        if self.is_playing() { self.play(Some(self.play_pos)) } else { Ok(()) }
    }

    pub fn update(&mut self) {
        let Some(playback) = &self.playback else { return };
        let cursor = playback.cursor.load(Ordering::Relaxed);
        if cursor >= playback.frames {
            self.stop();
        } else {
            self.play_pos = cursor as f64 / playback.frames as f64;
        }
    }

    pub fn draw(&mut self, ui: &Ui, suffix: &str) {
        self.update();
        if !self.error.is_empty() {
            let _red = ui.push_style_color(StyleColor::Text, [1.0, 0.35, 0.35, 1.0]);
            ui.text_wrapped(&self.error);
        }
        if !self.has_audio() {
            ui.text_disabled("Preview is not loaded.");
            return;
        }
        let playing = self.is_playing();
        if ui.button(format!("{}##audio_toggle{suffix}", if playing { ICON_PAUSE } else { ICON_PLAY })) {
            if playing {
                self.pause();
            } else if let Err(err) = self.play(None) {
                self.error = err;
            }
        }
        if ui.is_item_hovered() {
            ui.tooltip_text(if playing { "Pause" } else { "Play" });
        }
        ui.same_line();
        if ui.button(format!("{ICON_STOP}##audio_stop{suffix}")) {
            self.stop();
        }
        if ui.is_item_hovered() {
            ui.tooltip_text("Stop");
        }
        ui.same_line();
        ui.text(&self.display_name);
        ui.same_line();
        ui.text_disabled(format!("{} / {}", format_time(self.play_pos * self.duration), format_time(self.duration)));

        ui.set_next_item_width(-1.0);
        let mut pos = self.play_pos as f32;
        if ui.slider_config(format!("##audio_seek{suffix}"), 0.0, 1.0).display_format(NumericFormat::<f32>::new("").expect("valid format")).build(&mut pos)
            && let Err(err) = self.seek(f64::from(pos))
        {
            self.error = err;
        }

        ui.text_disabled("Volume");
        ui.same_line();
        ui.set_next_item_width(180.0);
        let mut volume = f32::from_bits(self.volume.load(Ordering::Relaxed)) * 100.0;
        if ui.slider_config(format!("##audio_volume{suffix}"), 0.0, 100.0).display_format(NumericFormat::<f32>::new("%.0f%%").expect("valid format")).build(&mut volume) {
            self.volume.store((volume / 100.0).to_bits(), Ordering::Relaxed);
        }
        ui.same_line();
        ui.text_disabled("Output");
        ui.same_line();
        ui.set_next_item_width(ui.content_region_avail_width().max(140.0));
        ui.combo_simple_string(format!("##audio_device{suffix}"), &mut self.device_idx, &self.devices);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_frame_clamps() {
        assert_eq!(seek_frame(0.5, 100), 50);
        assert_eq!(seek_frame(2.0, 100), 100);
        assert_eq!(seek_frame(-1.0, 100), 0);
    }

    #[test]
    fn load_file_decodes_a_wav_natively() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("hit.wav");
        let samples = (0..11_025).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        audio_native::decode::write_wav_i16(&audio_native::decode::DecodedAudio { samples, sample_rate: 22_050, channels: 1 }, &wav).unwrap();
        let mut player = InlineAudioPlayer::empty();
        player.load_file(&wav, "").unwrap();
        assert_eq!((player.duration, player.display_name.as_str()), (0.5, "hit.wav"));
        assert!(player.load_file(&dir.path().join("missing.wav"), "").is_err());
    }

    #[test]
    fn resample_keeps_duration() {
        let out = resample(&[0.0, 1.0, 0.0, -1.0], 44_100, 88_200);
        assert_eq!(out.len(), 8);
        assert_eq!(out[1], 0.5);
    }

}
