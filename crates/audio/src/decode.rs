//! Native decode of any audio file the toolkit reads: `symphonia` for WAV, MP3, Ogg Vorbis and FLAC,
//! `opus-decoder` for Ogg Opus, and `load_audio` to mix and resample to a fixed rate and channel count.

use std::path::Path;

use symphonia::core::codecs::audio::well_known::CODEC_ID_VORBIS;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as DecodeError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

pub struct DecodedAudio {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: u16,
}

impl DecodedAudio {
    pub fn mono(&self) -> Vec<f32> {
        let channels = usize::from(self.channels);
        self.samples.chunks_exact(channels).map(|frame| frame.iter().sum::<f32>() / channels as f32).collect()
    }
}

pub fn decode_audio_file(path: &Path) -> Result<DecodedAudio, String> {
    let bytes = source_vfs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
    // pedalboard keeps an MP3's encoder delay and padding; Vorbis is trimmed to its true length.
    decode_audio_bytes(bytes, extension, !extension.eq_ignore_ascii_case("mp3")).map_err(|e| format!("{}: {e}", path.display()))
}

/// `extension` is a probe hint; `gapless` trims encoder delay and padding where the stream records them.
pub fn decode_audio_bytes(bytes: Vec<u8>, extension: &str, gapless: bool) -> Result<DecodedAudio, String> {
    let decoded = if is_ogg_opus(&bytes) { decode_ogg_opus(&bytes)? } else { decode_symphonia(bytes, extension, gapless)? };
    if decoded.samples.is_empty() || decoded.sample_rate == 0 || decoded.channels == 0 {
        return Err("no audio samples".into());
    }
    Ok(decoded)
}

/// Decode `path` to interleaved f32 at `rate` with `channels` (1 = mono mix; more repeat the mono mix
/// unless the source already has that many channels).
pub fn load_audio(path: &Path, rate: u32, channels: u16) -> Result<Vec<f32>, String> {
    let audio = decode_audio_file(path)?;
    let planes: Vec<Vec<f32>> = if audio.channels == channels {
        (0..usize::from(channels)).map(|c| audio.samples.iter().skip(c).step_by(usize::from(channels)).copied().collect()).collect()
    } else {
        vec![audio.mono(); usize::from(channels)]
    };
    let planes: Vec<Vec<f32>> = planes.iter().map(|p| crate::dsp::resample(p, audio.sample_rate, rate)).collect();
    let frames = planes.first().map_or(0, Vec::len);
    Ok((0..frames).flat_map(|i| planes.iter().map(move |p| p[i])).collect())
}

pub fn decode_to_wav(source: &Path, destination: &Path) -> Result<(), String> {
    write_wav_i16(&decode_audio_file(source)?, destination)
}

pub fn write_wav_i16(audio: &DecodedAudio, destination: &Path) -> Result<(), String> {
    let spec = hound::WavSpec { channels: audio.channels, sample_rate: audio.sample_rate, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut writer = hound::WavWriter::create(destination, spec).map_err(|e| e.to_string())?;
    for &sample in &audio.samples {
        // pedalboard's writer floors the scaled sample.
        writer.write_sample((f64::from(sample) * 32768.0).floor().clamp(-32768.0, 32767.0) as i16).map_err(|e| e.to_string())?;
    }
    writer.finalize().map_err(|e| e.to_string())
}

thread_local! {
    /// The Vorbis decoder this thread last used, with the headers ([`vorbis_decoder_key`]) and gapless choice it was built
    /// from. A batch of lines from one encoder shares its setup header, and building a decoder from it costs a third of
    /// decoding a short line.
    static VORBIS_DECODER: std::cell::RefCell<Option<(Box<[u8]>, bool, Box<dyn AudioDecoder>)>> = const { std::cell::RefCell::new(None) };
}

/// The part of a Vorbis stream's headers a decoder is built from: all but the identification header's three bitrate
/// hints, which an encoder sets per stream and symphonia's decoder (0.6) skips.
fn vorbis_decoder_key(headers: &[u8]) -> Box<[u8]> {
    let mut key = headers.to_vec();
    if key.starts_with(b"\x01vorbis")
        && let Some(bitrates) = key.get_mut(16..28)
    {
        bitrates.fill(0);
    }
    key.into()
}

fn decode_symphonia(bytes: Vec<u8>, extension: &str, gapless: bool) -> Result<DecodedAudio, String> {
    let stream = MediaSourceStream::new(Box::new(std::io::Cursor::new(bytes)), Default::default());
    let mut hint = Hint::new();
    hint.with_extension(extension);
    let mut format = symphonia::default::get_probe().probe(&hint, stream, FormatOptions::default(), MetadataOptions::default()).map_err(|e| e.to_string())?;
    let track = format.default_track(TrackType::Audio).ok_or("no audio track")?;
    let track_id = track.id;
    let parameters = track.codec_params.as_ref().and_then(|p| p.audio()).ok_or("missing codec parameters")?;
    let vorbis_headers = parameters.extra_data.as_deref().filter(|_| parameters.codec == CODEC_ID_VORBIS).map(vorbis_decoder_key);
    let reused = vorbis_headers.as_ref().and_then(|headers| VORBIS_DECODER.take().filter(|(built_from, built_gapless, _)| built_from == headers && *built_gapless == gapless));
    let mut decoder = match reused {
        Some((_, _, mut decoder)) => {
            decoder.reset();
            decoder
        }
        None => symphonia::default::get_codecs().make_audio_decoder(parameters, &AudioDecoderOptions::default().gapless(gapless)).map_err(|e| e.to_string())?,
    };
    let mut decoded = DecodedAudio { samples: Vec::new(), sample_rate: 0, channels: 0 };
    let mut chunk = Vec::new();
    while let Some(packet) = format.next_packet().map_err(|e| e.to_string())? {
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(buffer) => {
                decoded.sample_rate = buffer.spec().rate();
                decoded.channels = buffer.spec().channels().count() as u16;
                chunk.clear();
                buffer.copy_to_vec_interleaved::<f32>(&mut chunk);
                decoded.samples.extend_from_slice(&chunk);
            }
            Err(DecodeError::IoError(_) | DecodeError::DecodeError(_)) => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    if let Some(headers) = vorbis_headers {
        VORBIS_DECODER.set(Some((headers, gapless, decoder)));
    }
    Ok(decoded)
}

/// Packets of the first logical stream in an Ogg file, each with the granule position of the page it ends on.
fn ogg_packets(bytes: &[u8]) -> Result<Vec<(Vec<u8>, u64)>, String> {
    let (mut at, mut packets, mut partial, mut serial) = (0, Vec::new(), Vec::new(), None);
    while at + 27 <= bytes.len() {
        if &bytes[at..at + 4] != b"OggS" {
            return Err(format!("bad Ogg page at byte {at}"));
        }
        let granule = u64::from_le_bytes(bytes[at + 6..at + 14].try_into().unwrap());
        let page_serial = u32::from_le_bytes(bytes[at + 14..at + 18].try_into().unwrap());
        let segments = usize::from(bytes[at + 26]);
        let lacing = bytes.get(at + 27..at + 27 + segments).ok_or("truncated Ogg page")?;
        let mut body = at + 27 + segments;
        let page_end = body + lacing.iter().map(|&l| usize::from(l)).sum::<usize>();
        let ours = *serial.get_or_insert(page_serial) == page_serial;
        for &length in lacing {
            let segment = bytes.get(body..body + usize::from(length)).ok_or("truncated Ogg page")?;
            body += usize::from(length);
            if !ours {
                continue;
            }
            partial.extend_from_slice(segment);
            if length < 255 {
                packets.push((std::mem::take(&mut partial), granule));
            }
        }
        at = page_end;
    }
    Ok(packets)
}

fn is_ogg_opus(bytes: &[u8]) -> bool {
    bytes.starts_with(b"OggS") && bytes.get(28..36) == Some(b"OpusHead")
}

fn decode_ogg_opus(bytes: &[u8]) -> Result<DecodedAudio, String> {
    let packets = ogg_packets(bytes)?;
    let head = &packets.first().ok_or("empty Ogg Opus stream")?.0;
    if head.len() < 19 || head[18] != 0 {
        return Err("Ogg Opus with a channel mapping table is not supported".into());
    }
    let channels = head[9];
    let pre_skip = usize::from(u16::from_le_bytes([head[10], head[11]]));
    let mut decoder = opus_decoder::OpusDecoder::new(48_000, usize::from(channels)).map_err(|e| e.to_string())?;
    let mut frame = vec![0f32; opus_decoder::OpusDecoder::MAX_FRAME_SIZE_48K * usize::from(channels)];
    let mut samples = Vec::new();
    let mut end_granule = 0;
    for (packet, granule) in packets.iter().skip(2) {
        let frames = decoder.decode_float(packet, &mut frame, false).map_err(|e| e.to_string())?;
        samples.extend_from_slice(&frame[..frames * usize::from(channels)]);
        end_granule = *granule;
    }
    // The last page's granule position is the true end; it trims the final frame's padding.
    let total = (end_granule as usize).min(samples.len() / usize::from(channels));
    samples.truncate(total * usize::from(channels));
    samples.drain(..(pre_skip * usize::from(channels)).min(samples.len()));
    Ok(DecodedAudio { samples, sample_rate: 48_000, channels: u16::from(channels) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ogg_opus_from_a_wwise_wem_decodes_to_its_sample_count() {
        // CELT-only 20 ms mono frames of digital silence (TOC 0xF8 + an empty frame) wrapped as Ogg Opus.
        let mut ogg = crate::wwise_vorbis::ogg::OggWriter::new(1);
        let mut head = b"OpusHead".to_vec();
        head.extend([1, 1]);
        head.extend(312u16.to_le_bytes());
        head.extend(48_000u32.to_le_bytes());
        head.extend([0, 0, 0]);
        ogg.packet(&head, 0);
        ogg.flush();
        ogg.packet(b"OpusTags\0\0\0\0\0\0\0\0", 0);
        ogg.flush();
        for n in 1..=5u64 {
            ogg.packet(&[0xF8], (n * 960).min(312 + 4000));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("line.opus");
        std::fs::write(&path, ogg.finish()).unwrap();
        let audio = decode_audio_file(&path).unwrap();
        assert_eq!((audio.sample_rate, audio.channels, audio.samples.len()), (48_000, 1, 4000));
    }

}
