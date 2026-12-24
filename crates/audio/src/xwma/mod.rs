//! Native xWMA (RIFF `XWMA`, WMAv2) encode/decode, replacing Microsoft's xWMAEncode.exe.
//!
//! The codec is ported from FFmpeg's WMA decoder (LGPL-2.1-or-later); the encoder writes the
//! bit-reservoir / variable-block-length stream layout xWMA implies, and picks output formats
//! the way xWMAEncode does.

mod codec;
mod decode;
mod encode;
mod tables;

use std::path::Path;

use codec::Params;
use decode::Decoder;

const WAVE_FORMAT_WMAUDIO2: u16 = 0x0161;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub sample_rate: u32,
    pub channels: u16,
    pub bit_rate: u32,
    pub block_align: u16,
}

/// xWMAEncode's choice for an input rate, channel count and requested bitrate (default 48 kbps),
/// measured from the tool; sources at other rates are resampled to the chosen rate.
pub fn select_format(input_rate: u32, channels: u16, bit_rate: Option<u32>) -> Result<Format, String> {
    let br = bit_rate.unwrap_or(48_000);
    let f = |sample_rate, bit_rate, block_align| Format { sample_rate, channels, bit_rate, block_align };
    Ok(match (channels, br) {
        (1, 20_000) if input_rate < 32_000 => f(22_050, 20_000, 929),
        (1, 20_000) => f(32_000, 20_000, 1280),
        (1, 32_000) => f(44_100, 32_000, 1487),
        (1, 48_000 | 64_000 | 96_000 | 160_000 | 192_000) => f(44_100, 48_000, 2230),
        (2, 20_000 | 48_000) if input_rate <= 32_000 => f(32_000, 48_000, 2304),
        (2, 20_000 | 48_000) if input_rate < 48_000 => f(44_100, 48_000, 2230),
        (2, 20_000 | 48_000) => f(48_000, 48_000, 1008),
        (2, 32_000) if input_rate < 32_000 => f(22_050, 32_000, 1487),
        (2, 32_000) if input_rate < 44_100 => f(32_000, 32_000, 1536),
        (2, 32_000) => f(44_100, 32_000, 1485),
        (2, 64_000) => f(48_000, 64_000, 2731),
        (2, 96_000) if input_rate < 48_000 => f(44_100, 96_000, 4459),
        (2, 96_000) => f(48_000, 96_000, 4096),
        (2, 160_000) => f(48_000, 160_000, 6827),
        (2, 192_000) if input_rate < 48_000 => f(44_100, 192_000, 8917),
        (2, 192_000) => f(48_000, 192_000, 8192),
        (1 | 2, _) => return Err(format!("bitrate must be 20000, 32000, 48000, 64000, 96000, 160000 or 192000, got {br}")),
        _ => return Err(format!("xWMA encoding supports mono or stereo, got {channels} channels")),
    })
}

/// The bitrate the codec was actually built for; some xWMAEncode headers carry a nominal one.
fn codec_bit_rate(f: &Format) -> u32 {
    match (f.channels, f.sample_rate, f.bit_rate) {
        (1, 22_050 | 32_000, 48_000 | 192_000) => 20_000,
        (1, 44_100, 96_000 | 192_000) => 48_000,
        (2, 22_050, 48_000 | 192_000) => 32_000,
        (2, 32_000, 192_000) => 48_000,
        (_, _, br) => br,
    }
}

/// xWMA has no extradata, so the WMA encoder flags are implied by the format: exp VLC, bit
/// reservoir, variable block length, and a block-size count that xWMAEncode lowers for 32 kHz mono.
fn flags2(f: &Format) -> u32 {
    if (f.channels, f.sample_rate) == (1, 32_000) { 23 } else { 31 }
}

pub struct Xwma<'a> {
    pub format: Format,
    pub dpds: Vec<u32>,
    pub data: &'a [u8],
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

pub fn parse(bytes: &[u8]) -> Result<Xwma<'_>, String> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"XWMA" {
        return Err("not an xWMA file".into());
    }
    let (mut format, mut dpds, mut data) = (None, Vec::new(), None);
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let size = le32(bytes, at + 4) as usize;
        let body = &bytes[at + 8..(at + 8 + size).min(bytes.len())];
        match &bytes[at..at + 4] {
            b"fmt " if body.len() >= 16 => {
                if le16(body, 0) != WAVE_FORMAT_WMAUDIO2 {
                    return Err(format!("unsupported xWMA format tag {:#x} (only WMAv2)", le16(body, 0)));
                }
                format = Some(Format {
                    channels: le16(body, 2),
                    sample_rate: le32(body, 4),
                    bit_rate: le32(body, 8) * 8,
                    block_align: le16(body, 12),
                });
            }
            b"dpds" => dpds = body.chunks_exact(4).map(|c| le32(c, 0)).collect(),
            b"data" => data = Some(body),
            _ => {}
        }
        at += 8 + size + (size & 1);
    }
    Ok(Xwma {
        format: format.ok_or("xWMA has no fmt chunk")?,
        dpds,
        data: data.ok_or("xWMA has no data chunk")?,
    })
}

pub fn write(format: &Format, dpds: &[u32], data: &[u8]) -> Vec<u8> {
    let mut fmt = Vec::with_capacity(18);
    fmt.extend_from_slice(&WAVE_FORMAT_WMAUDIO2.to_le_bytes());
    fmt.extend_from_slice(&format.channels.to_le_bytes());
    fmt.extend_from_slice(&format.sample_rate.to_le_bytes());
    fmt.extend_from_slice(&(format.bit_rate / 8).to_le_bytes());
    fmt.extend_from_slice(&format.block_align.to_le_bytes());
    fmt.extend_from_slice(&16u16.to_le_bytes());
    fmt.extend_from_slice(&0u16.to_le_bytes());
    let dpds: Vec<u8> = dpds.iter().flat_map(|v| v.to_le_bytes()).collect();
    let mut out = b"RIFF\0\0\0\0XWMA".to_vec();
    for (tag, body) in [(b"fmt ", &fmt[..]), (b"dpds", &dpds[..]), (b"data", data)] {
        out.extend_from_slice(tag);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        if body.len() % 2 == 1 {
            out.push(0);
        }
    }
    let riff = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff.to_le_bytes());
    out
}

pub struct Pcm {
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved.
    pub samples: Vec<i16>,
}

/// Decode an xWMA file's bytes to 16-bit PCM, trimmed to the length its dpds table declares.
pub fn decode(bytes: &[u8]) -> Result<Pcm, String> {
    let x = parse(bytes)?;
    let f = x.format;
    let channels = usize::from(f.channels);
    let mut decoder = Decoder::new(Params::new(f.sample_rate, channels, codec_bit_rate(&f), flags2(&f))?);
    let block = usize::from(f.block_align);
    if block == 0 || x.data.len() < block {
        return Err(format!("xWMA data ({} bytes) is smaller than one packet ({block})", x.data.len()));
    }
    let mut planar = vec![Vec::new(); channels];
    for packet in x.data.chunks_exact(block) {
        decoder.decode_packet(packet, &mut planar)?;
    }
    decoder.flush(&mut planar);
    // Two frames of MDCT priming come out before the first input sample (FFmpeg skips the same).
    let skip = 2 * decoder.frame_len();
    let decoded = planar[0].len().saturating_sub(skip);
    // xWMAEncode's dpds can count part of a frame past the last whole one; that tail is the
    // near-silent end of the overlap, so it is zero here.
    let frames = x.dpds.last().map_or(decoded, |&b| b as usize / (2 * channels));
    let mut samples = Vec::with_capacity(frames * channels);
    for i in skip..skip + frames {
        for ch in &planar {
            let v = ch.get(i).copied().unwrap_or(0.0);
            samples.push((v * 32768.0).round().clamp(-32768.0, 32767.0) as i16);
        }
    }
    Ok(Pcm { sample_rate: f.sample_rate, channels: f.channels, samples })
}

pub fn write_wav(path: &Path, pcm: &Pcm) -> Result<(), String> {
    let spec = hound::WavSpec {
        channels: pcm.channels,
        sample_rate: pcm.sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).map_err(|e| format!("{}: {e}", path.display()))?;
    for &s in &pcm.samples {
        w.write_sample(s).map_err(|e| e.to_string())?;
    }
    w.finalize().map_err(|e| e.to_string())
}

pub fn decode_file(xwm: &Path, wav: &Path) -> Result<(), String> {
    let bytes = source_vfs::read(xwm).map_err(|e| format!("{}: {e}", xwm.display()))?;
    write_wav(wav, &decode(&bytes).map_err(|e| format!("{}: {e}", xwm.display()))?)
}

pub use encode::{EncodeScratch, encode, encode_file, encode_file_with, encode_with, encode_with_scratch};

#[cfg(test)]
mod reference_tests {
    use super::*;

    fn ref_dir() -> Option<std::path::PathBuf> {
        std::env::var_os("XWMA_REF_DIR").map(Into::into)
    }

    /// Every `<name>.xwm` in `XWMA_REF_DIR` with a `<name>.ms.wav` that xWMAEncode.exe decoded from it.
    #[test]
    #[ignore = "needs XWMA_REF_DIR with xWMAEncode reference output"]
    fn decode_matches_xwmaencode() {
        let mut checked = 0;
        for entry in std::fs::read_dir(ref_dir().unwrap()).unwrap() {
            let path = entry.unwrap().path();
            let reference = path.with_extension("ms.wav");
            if path.extension().is_none_or(|e| e != "xwm") || !source_vfs::is_file(&reference) {
                continue;
            }
            let pcm = decode(&source_vfs::read(&path).unwrap()).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let expected: Vec<i16> = hound::WavReader::open(&reference).unwrap().samples::<i16>().map(Result::unwrap).collect();
            assert_eq!(pcm.samples.len(), expected.len(), "{}", path.display());
            // The last frame's worth may be the zero-padded tail.
            let body = expected.len().saturating_sub(2048 * usize::from(pcm.channels));
            let diff = |r: std::ops::Range<usize>| pcm.samples[r.clone()].iter().zip(&expected[r]).map(|(&a, &b)| (i32::from(a) - i32::from(b)).abs()).max().unwrap_or(0);
            let (worst, tail) = (diff(0..body), diff(body..expected.len()));
            let err: f64 = pcm.samples[..body].iter().zip(&expected).map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2)).sum();
            let sig: f64 = expected[..body].iter().map(|&b| f64::from(b).powi(2)).sum();
            let snr = 10.0 * (sig / err.max(1.0)).log10();
            println!("{}: max diff {worst}, tail {tail}, snr {snr:.1} dB", path.file_name().unwrap().to_string_lossy());
            // Noise-substituted bands differ by MS's own noise generator; everything else matches.
            // The final frame can differ: xWMAEncode decodes a last carried frame FFmpeg rejects.
            assert!(worst <= 2 || snr > 55.0, "{}: max diff {worst}, snr {snr:.1} dB", path.display());
            checked += 1;
        }
        assert!(checked > 0);
    }
}


#[cfg(test)]
mod round_trip_tests {
    use super::*;

    fn signal(rate: u32, channels: u16, seconds: f32) -> Pcm {
        let n = (rate as f32 * seconds) as usize;
        let mut seed = 12345u32;
        let mut samples = Vec::with_capacity(n * usize::from(channels));
        for i in 0..n {
            let t = i as f32 / rate as f32;
            let gate = if (t * 2.0).fract() < 0.6 { 1.0 } else { 0.0 };
            for c in 0..channels {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let noise = ((seed >> 16) as f32 / 32768.0 - 1.0) * 0.05;
                let f = 220.0 * (1.0 + 0.3 * f32::from(c)) * (1.0 + 0.01 * (t * 30.0).sin());
                let v = 0.4 * (t * f * std::f32::consts::TAU).sin() + 0.2 * (t * 3.0 * f * std::f32::consts::TAU).sin() + noise;
                samples.push((v * gate * 32767.0) as i16);
            }
        }
        Pcm { sample_rate: rate, channels, samples }
    }

    fn snr(a: &[i16], b: &[i16]) -> f64 {
        let err: f64 = a.iter().zip(b).map(|(&x, &y)| (f64::from(x) - f64::from(y)).powi(2)).sum();
        let sig: f64 = b.iter().map(|&y| f64::from(y).powi(2)).sum();
        10.0 * (sig / err.max(1.0)).log10()
    }

    #[test]
    fn encodes_and_decodes_every_native_format() {
        for (rate, ch, br, min_snr) in [
            (44_100, 1, 32_000, 12.0),
            (44_100, 1, 48_000, 15.0),
            (22_050, 1, 20_000, 10.0),
            (32_000, 1, 20_000, 8.0),
            (44_100, 2, 48_000, 12.0),
            (48_000, 2, 192_000, 25.0),
            (22_050, 2, 32_000, 10.0),
        ] {
            let pcm = signal(rate, ch, 2.3);
            let bytes = encode(&pcm, Some(br)).unwrap();
            let x = parse(&bytes).unwrap();
            assert_eq!((x.format.sample_rate, x.format.channels), (rate, ch));
            assert_eq!(x.data.len() % usize::from(x.format.block_align), 0);
            assert_eq!(x.dpds.len(), x.data.len() / usize::from(x.format.block_align));
            let out = decode(&bytes).unwrap();
            assert_eq!(out.samples.len(), pcm.samples.len(), "{rate} {ch} {br}");
            let s = snr(&out.samples, &pcm.samples);
            let kbps = (bytes.len() * 8) as f64 / 2.3 / 1000.0;
            println!("{rate} Hz {ch} ch {br}: snr {s:.1} dB, {kbps:.1} kbps");
            assert!(s > min_snr, "{rate} {ch} {br}: snr {s:.1}");
            assert!(kbps < f64::from(br) / 1000.0 * 1.25, "{rate} {ch} {br}: {kbps:.1} kbps");
        }
    }

    /// Encoder speedups must keep the bytes: these hashes were pinned from the encoder before its speedups.
    #[test]
    fn encoded_bytes_are_pinned() {
        let fnv1a = |bytes: &[u8]| bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
        let cases = [(24_000, 1, 32_000), (44_100, 1, 32_000), (22_050, 1, 20_000), (44_100, 2, 48_000), (22_050, 2, 32_000)];
        let memo = crate::dsp::ResampleMemo::default();
        for memo in [None, Some(&memo)] {
            let hashes: Vec<u64> = cases.iter().map(|&(rate, ch, br)| fnv1a(&encode_with(&signal(rate, ch, 2.3), Some(br), memo).unwrap())).collect();
            assert_eq!(hashes, [18429212389688749045, 5560505725368873131, 11602210012785378919, 1016164959423211139, 9804329943524917737]);
        }
    }

}

