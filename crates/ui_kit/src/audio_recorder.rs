//! Microphone capture on the default input device: mono f32 at the device's own rate.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

pub struct MicRecorder {
    stream: cpal::Stream,
    data: Arc<Mutex<Vec<f32>>>,
    pub sample_rate: u32,
    started: Instant,
}

impl MicRecorder {
    pub fn start() -> Result<Self, String> {
        let device = cpal::default_host().default_input_device().ok_or("no audio input device")?;
        let supported = device.default_input_config().map_err(|e| e.to_string())?;
        let format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        let (sample_rate, channels) = (config.sample_rate, usize::from(config.channels));
        let data = Arc::new(Mutex::new(Vec::new()));
        let stream = match format {
            cpal::SampleFormat::F32 => build(&device, config, channels, data.clone(), |s: f32| s),
            cpal::SampleFormat::I16 => build(&device, config, channels, data.clone(), |s: i16| f32::from(s) / 32768.0),
            cpal::SampleFormat::I32 => build(&device, config, channels, data.clone(), |s: i32| (f64::from(s) / 2_147_483_648.0) as f32),
            other => return Err(format!("unsupported input sample format {other}")),
        }?;
        stream.play().map_err(|e| e.to_string())?;
        Ok(Self { stream, data, sample_rate, started: Instant::now() })
    }

    pub fn seconds(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn stop(self) -> Vec<f32> {
        let _ = self.stream.pause();
        drop(self.stream);
        std::mem::take(&mut *self.data.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

fn build<T: cpal::SizedSample + Send + 'static>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    channels: usize,
    sink: Arc<Mutex<Vec<f32>>>,
    to_f32: fn(T) -> f32,
) -> Result<cpal::Stream, String> {
    device
        .build_input_stream(
            config,
            move |input: &[T], _| {
                let mut buffer = sink.lock().unwrap_or_else(|e| e.into_inner());
                buffer.extend(input.chunks(channels).map(|frame| to_f32(frame[0])));
            },
            |err| log::error!(target: "ui_kit.audio_recorder", "Recording error: {err}"),
            None,
        )
        .map_err(|e| e.to_string())
}

pub fn write_wav(path: &std::path::Path, samples: &[f32], sample_rate: u32) -> Result<(), String> {
    let pcm: Vec<i16> = samples.iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16).collect();
    audio_native::wav::write_pcm16_mono(path, &pcm, sample_rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_wav_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rec.wav");
        write_wav(&path, &[0.0, 0.5, -0.5, 2.0], 16000).unwrap();
        let (samples, rate) = audio_native::wav::load_wav_mono_f32(&path).unwrap();
        assert_eq!(rate, 16000);
        assert_eq!(samples.len(), 4);
        assert!((samples[1] - 0.5).abs() < 1e-3 && samples[3] > 0.99);
    }
}
