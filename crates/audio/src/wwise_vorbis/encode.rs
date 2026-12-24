//! Mono PCM as a Wwise Vorbis `.wem`: a libvorbis stream with the fields Wwise strips taken out again, the inverse of
//! [`super::wem_to_ogg`].

use std::num::{NonZeroU32, NonZeroU8};

use super::headers::strip_setup;
use super::packets::strip_audio_packet;
use super::{CodebookTable, INLINE_VORB_FMT_SIZE, WWISE_VORBIS};

/// The rate of every Starfield voice line.
pub const VOICE_RATE: u32 = 44_100;
/// About 60 kbit/s, like Starfield's own lines; from 0.2 up the codebooks grow past [`DECODE_ALLOC`].
const VOICE_QUALITY: f32 = 0.19;
const BLOCKSIZE_EXPONENTS: (u8, u8) = (8, 11);
/// What the decoder allocates for the setup. Starfield's lines, whose codebooks have as many entries, ask for 15,892.
const DECODE_ALLOC: u32 = 20_480;
const MONO_CHANNEL_CONFIG: u32 = 0x4101;

pub struct VoiceEncoder {
    /// The setup packet libvorbis writes for a voice line, and its stripped form.
    setup: (Vec<u8>, Vec<u8>),
    /// The decoder keeps the codebooks it unpacks under this.
    setup_hash: u32,
    long_block_modes: Vec<bool>,
}

fn ogg_stream(samples: &[f32]) -> Result<Vec<u8>, String> {
    let rate = NonZeroU32::new(VOICE_RATE).ok_or("zero sample rate")?;
    let mut sink = Vec::new();
    let mut encoder = vorbis_rs::VorbisEncoderBuilder::new_with_serial(rate, NonZeroU8::MIN, &mut sink, 1)
        .bitrate_management_strategy(vorbis_rs::VorbisBitrateManagementStrategy::QualityVbr { target_quality: VOICE_QUALITY })
        .build()
        .map_err(|e| e.to_string())?;
    for block in samples.chunks(4096) {
        encoder.encode_audio_block([block]).map_err(|e| e.to_string())?;
    }
    encoder.finish().map_err(|e| e.to_string())?;
    Ok(sink)
}

/// The packets of a single-stream Ogg file.
fn ogg_packets(mut ogg: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let mut packets = Vec::new();
    let mut open: Vec<u8> = Vec::new();
    while !ogg.is_empty() {
        let segments = usize::from(*ogg.get(26).ok_or("short Ogg page")?);
        let lacing = ogg.get(27..27 + segments).ok_or("short Ogg page")?;
        let mut at = 27 + segments;
        for &length in lacing {
            open.extend_from_slice(ogg.get(at..at + usize::from(length)).ok_or("short Ogg page")?);
            at += usize::from(length);
            if length < 255 {
                packets.push(std::mem::take(&mut open));
            }
        }
        ogg = &ogg[at..];
    }
    Ok(packets)
}

impl VoiceEncoder {
    /// Fails when a codebook of the voice setup is not in `codebooks`.
    pub fn new(codebooks: &CodebookTable) -> Result<Self, String> {
        let mut packets = ogg_packets(&ogg_stream(&[0.0; 4096])?)?;
        if packets.len() < 3 {
            return Err("libvorbis wrote no setup packet".into());
        }
        let setup = packets.swap_remove(2);
        let stripped = strip_setup(&setup, 1, codebooks)?;
        let setup_hash = stripped.header.iter().fold(0x811C_9DC5, |hash: u32, b| (hash ^ u32::from(*b)).wrapping_mul(0x0100_0193));
        Ok(Self { setup: (setup, stripped.header), setup_hash, long_block_modes: stripped.long_block_modes })
    }

    /// `samples`: mono at [`VOICE_RATE`].
    // shortcut: no seek table, so a line resumed part way starts over; add one if saves made mid-line need it.
    pub fn encode(&self, samples: &[f32]) -> Result<Vec<u8>, String> {
        let packets = ogg_packets(&ogg_stream(samples)?)?;
        let [_, _, setup, audio @ ..] = packets.as_slice() else { return Err("libvorbis wrote no audio".into()) };
        if *setup != self.setup.0 {
            return Err("libvorbis changed its setup packet".into());
        }
        let mode_bits = super::ilog(self.long_block_modes.len() as u32 - 1);
        let mut data = Vec::new();
        let mut sized = |packet: &[u8]| -> Result<usize, String> {
            let size = u16::try_from(packet.len()).map_err(|_| "a Vorbis packet is too long")?;
            data.extend_from_slice(&size.to_le_bytes());
            data.extend_from_slice(packet);
            Ok(packet.len())
        };
        sized(&self.setup.1)?;
        let (mut longest, mut decoded, mut previous) = (0, 0u32, None);
        for packet in audio {
            let (mode, stripped) = strip_audio_packet(packet, mode_bits, &self.long_block_modes)?;
            longest = longest.max(sized(&stripped)?);
            let size = 1u32 << if self.long_block_modes[mode] { BLOCKSIZE_EXPONENTS.1 } else { BLOCKSIZE_EXPONENTS.0 };
            decoded += previous.map_or(0, |previous: u32| previous / 4 + size / 4);
            previous = Some(size);
        }
        let frames = (samples.len() as u32).min(decoded);
        let (audio_offset, data_len) = (self.setup.1.len() as u32 + 2, data.len() as u32);
        let extra = u16::try_from(decoded - frames).map_err(|_| "the last Vorbis block is too long")?;

        let mut fmt = Vec::with_capacity(INLINE_VORB_FMT_SIZE);
        fmt.extend_from_slice(&WWISE_VORBIS.to_le_bytes());
        fmt.extend_from_slice(&1u16.to_le_bytes());
        fmt.extend_from_slice(&VOICE_RATE.to_le_bytes());
        fmt.extend_from_slice(&((u64::from(data_len) * u64::from(VOICE_RATE) / u64::from(frames.max(1))) as u32).to_le_bytes());
        fmt.extend_from_slice(&[0; 4]);
        fmt.extend_from_slice(&((INLINE_VORB_FMT_SIZE - 18) as u16).to_le_bytes());
        fmt.extend_from_slice(&[0; 2]);
        fmt.extend_from_slice(&MONO_CHANNEL_CONFIG.to_le_bytes());
        // The loop is the whole line: first packet, end, then the frames to skip at either.
        for v in [frames, audio_offset, data_len, u32::from(extra) << 16, 0, audio_offset] {
            fmt.extend_from_slice(&v.to_le_bytes());
        }
        fmt.extend_from_slice(&(longest as u16).to_le_bytes());
        fmt.extend_from_slice(&extra.to_le_bytes());
        for v in [DECODE_ALLOC, DECODE_ALLOC, self.setup_hash] {
            fmt.extend_from_slice(&v.to_le_bytes());
        }
        fmt.extend_from_slice(&[BLOCKSIZE_EXPONENTS.0, BLOCKSIZE_EXPONENTS.1]);

        let mut wem = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        wem.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        wem.extend_from_slice(&fmt);
        wem.extend_from_slice(b"data");
        wem.extend_from_slice(&data_len.to_le_bytes());
        wem.extend_from_slice(&data);
        let riff = (wem.len() - 8) as u32;
        wem[4..8].copy_from_slice(&riff.to_le_bytes());
        Ok(wem)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wwise_vorbis::{codebooks_in, wem_to_ogg};

    /// `STARFIELD_EXE`: the installed executable, whose codebook table the stream names.
    #[test]
    #[ignore = "reads a Starfield install"]
    fn a_line_decodes_to_the_samples_it_was_encoded_from() {
        let codebooks = codebooks_in(std::path::Path::new(&std::env::var("STARFIELD_EXE").unwrap())).unwrap();
        let samples: Vec<f32> = (0..50_000).map(|i| (i as f32 * 0.05).sin() * 0.4 * (i as f32 / 9_000.0).sin()).collect();
        let wem = VoiceEncoder::new(&codebooks).unwrap().encode(&samples).unwrap();
        let ogg = wem_to_ogg(&wem, &codebooks).unwrap();
        let decoded = crate::decode::decode_audio_bytes(ogg, "ogg", true).unwrap();
        assert_eq!((decoded.sample_rate, decoded.channels, decoded.samples.len()), (VOICE_RATE, 1, samples.len()));
        let error = samples.iter().zip(&decoded.samples).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
        assert!(error < 0.05, "{error}");
    }
}
