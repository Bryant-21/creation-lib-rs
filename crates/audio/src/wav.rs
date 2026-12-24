use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Load a PCM WAV as mono f32 in [-1, 1] (channels averaged). Integer PCM only.
pub fn load_wav_mono_f32(path: &Path) -> Result<(Vec<f32>, u32), String> {
    let mut reader = hound::WavReader::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let spec = reader.spec();
    if spec.sample_format != hound::SampleFormat::Int {
        return Err(format!("unsupported WAV sample format: {:?}", spec.sample_format));
    }
    let scale = match spec.bits_per_sample {
        8 => 128.0,
        16 => 32768.0,
        24 => 8_388_608.0,
        32 => 2_147_483_648.0,
        bits => return Err(format!("unsupported WAV sample width: {} bytes", bits / 8)),
    };
    let samples: Vec<f32> = reader
        .samples::<i32>()
        .map(|s| s.map(|v| v as f32 / scale))
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    let channels = spec.channels as usize;
    let mono = if channels > 1 {
        samples
            .chunks_exact(channels)
            .map(|frame| frame.iter().sum::<f32>() / channels as f32)
            .collect()
    } else {
        samples
    };
    Ok((mono, spec.sample_rate))
}

pub fn write_pcm16_mono(path: &Path, pcm: &[i16], sample_rate: u32) -> Result<(), String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).map_err(|e| e.to_string())?;
    for &sample in pcm {
        writer.write_sample(sample).map_err(|e| e.to_string())?;
    }
    writer.finalize().map_err(|e| e.to_string())
}

pub fn build_cue_chunk(marker_defs: &[(u32, String)]) -> Vec<u8> {
    let mut chunk = Vec::new();
    chunk.extend_from_slice(b"cue ");
    chunk.extend_from_slice(&(4 + marker_defs.len() as u32 * 24).to_le_bytes());
    chunk.extend_from_slice(&(marker_defs.len() as u32).to_le_bytes());
    for (i, (pos, _)) in marker_defs.iter().enumerate() {
        for word in [i as u32 + 1, *pos, 0x6461_7461, 0, 0, *pos] {
            chunk.extend_from_slice(&word.to_le_bytes());
        }
    }
    chunk
}

pub fn build_smpl_chunk(loop_start: u32, loop_end: u32, sample_rate: u32) -> Vec<u8> {
    let mut chunk = Vec::new();
    chunk.extend_from_slice(b"smpl");
    chunk.extend_from_slice(&60u32.to_le_bytes());
    // manufacturer, product, sample period, MIDI unity note, pitch fraction,
    // SMPTE format, SMPTE offset, loop count, sampler data, then the one loop
    // (cue id, forward type, start, end, fraction, infinite play count).
    let period = (1e9 / f64::from(sample_rate)) as u32;
    for word in [0, 0, period, 60, 0, 0, 0, 1, 0, 0, 0, loop_start, loop_end, 0, 0] {
        chunk.extend_from_slice(&u32::to_le_bytes(word));
    }
    chunk
}

pub fn build_label_chunk(marker_defs: &[(u32, String)]) -> Vec<u8> {
    let mut adtl = Vec::new();
    for (i, (_, label)) in marker_defs.iter().enumerate() {
        let mut text = label.as_bytes().to_vec();
        text.push(0);
        adtl.extend_from_slice(b"labl");
        adtl.extend_from_slice(&(4 + text.len() as u32).to_le_bytes());
        adtl.extend_from_slice(&(i as u32 + 1).to_le_bytes());
        adtl.extend_from_slice(&text);
    }
    let mut chunk = Vec::new();
    chunk.extend_from_slice(b"LIST");
    chunk.extend_from_slice(&(adtl.len() as u32 + 4).to_le_bytes());
    chunk.extend_from_slice(b"adtl");
    chunk.extend_from_slice(&adtl);
    chunk
}

/// True if the WAV has smpl (loop) or cue (marker) chunks, which xWMAEncode would discard.
pub fn has_loop_or_cue_markers(path: &Path) -> bool {
    let Ok(mut file) = source_vfs::open(path) else { return false };
    let mut header = [0u8; 12];
    if file.read_exact(&mut header).is_err() || &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
        return false;
    }
    loop {
        let mut chunk_header = [0u8; 8];
        if file.read_exact(&mut chunk_header).is_err() {
            return false;
        }
        if &chunk_header[..4] == b"smpl" || &chunk_header[..4] == b"cue " {
            return true;
        }
        let size = i64::from(u32::from_le_bytes(chunk_header[4..].try_into().unwrap()));
        if file.seek(SeekFrom::Current(size + (size & 1))).is_err() {
            return false;
        }
    }
}

/// Mono PCM16 WAV, with cue/smpl/label chunks appended when there are at least two markers and a loop.
pub fn write_wav_with_markers(
    path: &Path,
    pcm: &[i16],
    sample_rate: u32,
    marker_defs: &[(u32, String)],
    loop_points: Option<(u32, u32)>,
) -> Result<(), String> {
    write_pcm16_mono(path, pcm, sample_rate)?;
    let (Some((start, end)), true) = (loop_points, marker_defs.len() >= 2) else {
        return Ok(());
    };
    let io = |e: std::io::Error| e.to_string();
    let mut file = OpenOptions::new().read(true).write(true).open(path).map_err(io)?;
    file.seek(SeekFrom::End(0)).map_err(io)?;
    file.write_all(&build_cue_chunk(marker_defs)).map_err(io)?;
    file.write_all(&build_smpl_chunk(start, end, sample_rate)).map_err(io)?;
    file.write_all(&build_label_chunk(marker_defs)).map_err(io)?;
    let size = file.stream_position().map_err(io)? - 8;
    file.seek(SeekFrom::Start(4)).map_err(io)?;
    file.write_all(&(size as u32).to_le_bytes()).map_err(io)
}
