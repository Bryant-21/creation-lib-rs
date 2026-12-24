//! WMAv2 encoder writing xWMA packets: full-length blocks, per-band exponents from the spectrum,
//! total-gain search against a bit-reservoir budget, and frames packed across packets the way
//! the FFmpeg/xWMAEncode decoders read them.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use crate::dsp::ResampleMemo;

use super::codec::{total_gain_to_bits, BitWriter, Mdct, Params};
use super::tables::{EXP_HUFFBITS, EXP_HUFFCODES};
use super::{codec_bit_rate, flags2, select_format, write, Format, Pcm};

const MAX_GAIN: i32 = 1024;
/// Exponents follow the band level to this power: quiet bands get coarser steps than equal-SNR would give them.
const ENVELOPE_GAMMA: f64 = 0.3;
/// Dead-zone rounding: small coefficients go to zero, freeing bits for the strong ones.
const ROUNDING: f64 = 0.4;

struct Encoder {
    p: Params,
    mdct: Mdct,
    block_bits: u32,
}

/// The encoder of a format; its tables and MDCT plan are the same for every stream, so one is built a process.
fn encoder(format: &Format, channels: usize) -> Result<Arc<Encoder>, String> {
    static ENCODERS: Mutex<Vec<((u32, usize, u32, u32), Arc<Encoder>)>> = Mutex::new(Vec::new());
    let key = (format.sample_rate, channels, codec_bit_rate(format), flags2(format));
    let mut encoders = ENCODERS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, encoder)) = encoders.iter().find(|(built, _)| *built == key) {
        return Ok(encoder.clone());
    }
    let p = Params::new(key.0, key.1, key.2, key.3)?;
    let encoder = Arc::new(Encoder { mdct: Mdct::new(p.frame_len), block_bits: p.block_size_bits(), p });
    encoders.push((key, encoder.clone()));
    Ok(encoder)
}

/// The least magnitude that quantizes to 1 at `step`. The quantized level never falls as the magnitude
/// rises, so the coefficients of a band that code are those at or above it: a compare each.
fn least_coded(step: f64) -> f32 {
    let scaled = |c: f32| f64::from(c) / step + ROUNDING;
    let mut least = ((1.0 - ROUNDING) * step) as f32;
    while least > 0.0 && scaled(least) >= 1.0 {
        least = least.next_down();
    }
    while scaled(least) < 1.0 {
        least = least.next_up();
    }
    least
}

#[derive(Default)]
struct Channel {
    exps: Vec<i32>,
    coefs: Vec<f32>,
    /// `10^(exp/16)` per band and for the largest exponent, so the gain search doesn't redo the `powf`.
    levels: Vec<f64>,
    max_level: f64,
    peaks: Vec<f32>,
}

impl Encoder {
    #[cfg(test)]
    fn channel(&self, coefs: Vec<f32>) -> Channel {
        let mut ch = Channel {
            coefs,
            ..Channel::default()
        };
        self.update_channel(&mut ch);
        ch
    }

    fn update_channel(&self, ch: &mut Channel) {
        let coefs = &ch.coefs;
        ch.exps.clear();
        ch.peaks.clear();
        let mut pos = 0;
        for &size in &self.p.exponent_bands[0] {
            let band = &coefs[pos..(pos + size).min(coefs.len())];
            let rms =
                (band.iter().map(|c| f64::from(*c).powi(2)).sum::<f64>() / size as f64).sqrt();
            ch.exps
                .push((ENVELOPE_GAMMA * 16.0 * (rms + 1e-9).log10()).round() as i32);
            let coded_end = (pos + size).min(self.p.coefs_end[0]);
            let peak = if pos < coded_end {
                coefs[pos..coded_end]
                    .iter()
                    .fold(0.0f32, |peak, c| peak.max(c.abs()))
            } else {
                0.0
            };
            ch.peaks.push(peak);
            pos += size;
        }
        let shift = 95 - ch.exps.iter().max().copied().unwrap_or(0);
        let mut last = 36;
        for e in &mut ch.exps {
            last = (*e + shift).clamp((last - 60).max(-60), (last + 60).min(95));
            *e = last;
        }
        static LEVELS: std::sync::LazyLock<[f64; 156]> = std::sync::LazyLock::new(|| {
            std::array::from_fn(|i| 10f64.powf(f64::from(i as i32 - 60) / 16.0))
        });
        let levels = &*LEVELS;
        let level = |e: i32| levels[(e + 60) as usize];
        ch.max_level = ch.exps.iter().max().map_or(1.0, |&e| level(e));
        ch.levels.clear();
        ch.levels.extend(ch.exps.iter().map(|&e| level(e)));
    }

    /// The nonzero quantized coefficients at `gain`, each with its index, or `None` when one reaches
    /// the gain's limit.
    fn quantize(&self, ch: &Channel, gain: i32) -> Option<Vec<(usize, i32)>> {
        let n = self.p.coefs_end[0];
        let mult = 10f64.powf(f64::from(gain) * 0.05) / ch.max_level / (self.p.frame_len / 2) as f64;
        let limit = f64::from(1u32 << total_gain_to_bits(gain));
        let mut out = Vec::new();
        let mut pos = 0;
        for ((&size, &level), &peak) in self.p.exponent_bands[0].iter().zip(&ch.levels).zip(&ch.peaks) {
            let end = (pos + size).min(n);
            let step = level * mult;
            // A coefficient quantizes to the floor of this (`limit` is whole, so both reach it together) with its sign. It never
            // falls as the magnitude rises, so the band's peak says whether any coefficient reaches the limit and whether all are zero.
            let scaled = |c: f32| (f64::from(c) / step).abs() + ROUNDING;
            let top = scaled(peak);
            if top >= limit {
                return None;
            }
            if top >= 1.0 {
                let least = least_coded(step);
                for (index, &c) in (pos..end).zip(&ch.coefs[pos..end]) {
                    if c.abs() >= least {
                        // A cast floors what is not negative, without the call `floor` makes.
                        let value = scaled(c) as i32;
                        out.push((index, if c.is_sign_negative() { -value } else { value }));
                    }
                }
            }
            pos = end;
        }
        debug_assert_eq!(pos, n);
        Some(out)
    }

    /// Whether the unpadded frame at `gain` takes at most `budget` bits: the length of [`Self::frame`], counted without
    /// building it and given up once it passes the budget.
    fn fits(&self, chans: &[Channel], gain: i32, force_coded: bool, budget: usize) -> bool {
        let limit = f64::from(1u32 << total_gain_to_bits(gain));
        let scale = 10f64.powf(f64::from(gain) * 0.05);
        let mult = |ch: &Channel| scale / ch.max_level / (self.p.frame_len / 2) as f64;
        let scaled = |c: f32, step: f64| (f64::from(c) / step).abs() + ROUNDING;
        let mut coded = [force_coded; 2];
        for (ch, coded) in chans.iter().zip(&mut coded) {
            let mult = mult(ch);
            for (&level, &peak) in ch.levels.iter().zip(&ch.peaks) {
                let top = scaled(peak, level * mult);
                if top >= limit {
                    return false;
                }
                *coded |= top >= 1.0;
            }
        }
        let mut bits = self.block_bits as usize + usize::from(chans.len() == 2) + chans.len();
        if !coded[..chans.len()].contains(&true) {
            return bits <= budget;
        }
        bits += 7 * (1 + (gain - 1) as usize / 127);
        let escape_bits = total_gain_to_bits(gain) as usize + self.p.frame_len_bits;
        let mut coding = [0u16; 2048];
        let n = self.p.coefs_end[0];
        for (i, ch) in chans.iter().enumerate().filter(|(i, _)| coded[*i]) {
            if self.p.use_noise_coding {
                bits += self.p.exponent_high_bands[0].len();
            }
            let mut last = 36;
            for &e in &ch.exps {
                bits += usize::from(EXP_HUFFBITS[(e - last + 60) as usize]);
                last = e;
            }
            let t = &self.p.coef[usize::from(i == 1)];
            let mult = mult(ch);
            let (mut pos, mut next) = (0, 0);
            for ((&size, &level), &peak) in self.p.exponent_bands[0].iter().zip(&ch.levels).zip(&ch.peaks) {
                let end = (pos + size).min(n);
                let step = level * mult;
                if scaled(peak, step) >= 1.0 {
                    let least = least_coded(step);
                    // Which code is hard to predict, so they are gathered without a branch first.
                    let mut found = 0;
                    for (index, &c) in (pos..end).zip(&ch.coefs[pos..end]) {
                        coding[found] = index as u16;
                        found += usize::from(c.abs() >= least);
                    }
                    for &index in &coding[..found] {
                        let index = usize::from(index);
                        let a = scaled(ch.coefs[index], step) as usize;
                        let run = index - next;
                        next = index + 1;
                        let code = if a <= t.levels.len() && run < t.levels[a - 1] as usize { run + t.int[a - 1] as usize } else { 0 };
                        bits += usize::from(t.bits[code]) + 1 + if code == 0 { escape_bits } else { 0 };
                        if bits > budget {
                            return false;
                        }
                    }
                }
                pos = end;
            }
            if next < n {
                bits += usize::from(t.bits[1]);
            }
        }
        bits <= budget
    }

    /// Frame bits (without the per-packet block-size reset prefix). `pad` zero-valued escapes are
    /// appended after the last coefficient to stretch a frame across a packet boundary.
    fn frame(&self, chans: &[Channel], gain: i32, pad: usize, force_coded: bool) -> Option<BitWriter> {
        let quant: Vec<Vec<(usize, i32)>> = chans.iter().map(|c| self.quantize(c, gain)).collect::<Option<_>>()?;
        let mut coded: Vec<bool> = quant.iter().map(|q| !q.is_empty()).collect();
        if pad > 0 || force_coded {
            coded.fill(true);
        }
        let mut w = BitWriter::default();
        w.put(self.block_bits, 0);
        if chans.len() == 2 {
            w.push(true);
        }
        for &c in &coded {
            w.push(c);
        }
        if !coded.iter().any(|&c| c) {
            return Some(w);
        }
        let mut v = gain - 1;
        while v >= 127 {
            w.put(7, 127);
            v -= 127;
        }
        w.put(7, v as u32);
        let coef_nb_bits = total_gain_to_bits(gain);
        if self.p.use_noise_coding {
            for _ in coded.iter().filter(|&&c| c) {
                w.put(self.p.exponent_high_bands[0].len() as u32, 0);
            }
        }
        for (ch, _) in chans.iter().zip(&coded).filter(|(_, c)| **c) {
            let mut last = 36;
            for &e in &ch.exps {
                let code = (e - last + 60) as usize;
                w.put(u32::from(EXP_HUFFBITS[code]), EXP_HUFFCODES[code]);
                last = e;
            }
        }
        let mut pad = pad;
        for (i, q) in quant.iter().enumerate().filter(|(i, _)| coded[*i]) {
            let t = &self.p.coef[usize::from(i == 1)];
            // One past the last coded coefficient: the zeros from there to the next are its run.
            let mut next = 0;
            for &(index, level) in q {
                let run = index - next;
                next = index + 1;
                let a = level.unsigned_abs() as usize;
                let code = if a <= t.levels.len() && run < t.levels[a - 1] as usize { run + t.int[a - 1] as usize } else { 0 };
                w.put(u32::from(t.bits[code]), t.codes[code]);
                if code == 0 {
                    w.put(coef_nb_bits, a as u32);
                    w.put(self.p.frame_len_bits as u32, run as u32);
                }
                w.push(level > 0);
            }
            let run = self.p.coefs_end[0] - next;
            let room = run.min(pad);
            for _ in 0..room {
                w.put(u32::from(t.bits[0]), t.codes[0]);
                w.put(coef_nb_bits, 0);
                w.put(self.p.frame_len_bits as u32, 0);
                w.push(true);
            }
            pad -= room;
            if run > room {
                w.put(u32::from(t.bits[1]), t.codes[1]);
            }
        }
        (pad == 0).then_some(w)
    }

    /// Smallest gain (best quality) whose frame fits `budget`, padded up to `min_bits`.
    fn best_frame(&self, chans: &[Channel], budget: usize, min_bits: usize, force_coded: bool) -> Result<BitWriter, String> {
        let fits = |g: i32| self.fits(chans, g, force_coded, budget);
        let (mut lo, mut hi) = (1, MAX_GAIN);
        if !fits(hi) {
            return Err("frame does not fit the packet budget".into());
        }
        while lo < hi {
            let mid = (lo + hi) / 2;
            if fits(mid) {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        let best = self.frame(chans, hi, 0, force_coded).ok_or("frame does not fit the packet budget")?;
        if best.len >= min_bits {
            return Ok(best);
        }
        let (mut gain, mut pad) = (hi, 1);
        loop {
            match self.frame(chans, gain, pad, force_coded) {
                Some(w) if w.len >= min_bits => return Ok(w),
                Some(w) => pad += (min_bits - w.len).div_ceil(32),
                // The escapes go in the trailing zero run; a dense spectrum leaves too few zeros, and
                // a coarser gain zeroes more of the tail.
                None if gain < MAX_GAIN => (gain, pad) = (gain + 1, 1),
                None => return Err("no room to pad a frame across the packet".into()),
            }
        }
    }
}

struct Packer {
    block_bits: usize,
    header_bits: usize,
    offset_bits: u32,
    reset_bits: usize,
    packets: Vec<u8>,
    payload: BitWriter,
    has_carry: bool,
    carry: usize,
    ends: usize,
    started: usize,
    index: u32,
}

impl Packer {
    fn capacity(&self) -> usize {
        self.block_bits - self.header_bits
    }

    fn remaining(&self) -> usize {
        self.capacity() - self.payload.len
    }

    fn field(&self) -> usize {
        self.ends + usize::from(!self.has_carry)
    }

    fn reset_prefix(&self) -> usize {
        if self.started == 0 { self.reset_bits } else { 0 }
    }

    /// (min, max) frame bits the next frame may take here, prefix excluded: a frame may spill at
    /// most `max_carry` bits into the next packet, and a 16th frame end needs a spill.
    fn bounds(&self, max_carry: usize) -> (usize, usize) {
        let rem = self.remaining() - self.reset_prefix();
        let min = if self.field() >= 15 { rem + 1 } else { 0 };
        (min, rem + max_carry)
    }

    fn add(&mut self, frame: &BitWriter) -> Vec<u32> {
        let mut bits = BitWriter::default();
        bits.put(self.reset_prefix() as u32, 0);
        bits.append(frame, 0, frame.len);
        self.started += 1;
        let rem = self.remaining();
        let mut closed = Vec::new();
        if bits.len <= rem {
            self.payload.append(&bits, 0, bits.len);
            self.ends += 1;
            if bits.len == rem {
                closed.push(self.close(0));
            }
        } else {
            self.payload.append(&bits, 0, rem);
            closed.push(self.close(bits.len - rem));
            self.payload.append(&bits, rem, bits.len);
            self.ends = 1;
        }
        closed.into_iter().map(|e| e as u32).collect()
    }

    /// Writes the packet; returns how many frames ended in it. `spill` bits continue next.
    fn close(&mut self, spill: usize) -> usize {
        let mut w = BitWriter::default();
        w.put(4, self.index & 15);
        w.put(4, self.field() as u32);
        w.put(self.offset_bits, self.carry as u32);
        w.append(&self.payload, 0, self.payload.len);
        while w.len < self.block_bits {
            w.push(false);
        }
        self.packets.extend_from_slice(&w.bytes);
        let ends = self.ends;
        self.index += 1;
        self.payload = BitWriter::default();
        self.has_carry = spill > 0;
        self.carry = spill;
        self.ends = 0;
        self.started = 0;
        ends
    }
}

fn planar_at(pcm: &Pcm, rate: u32, memo: Option<&ResampleMemo>) -> Vec<Vec<f32>> {
    let ch = usize::from(pcm.channels);
    (0..ch)
        .map(|c| {
            let mono: Vec<f32> = pcm.samples.iter().skip(c).step_by(ch).map(|&s| f32::from(s) / 32768.0).collect();
            match memo {
                Some(memo) => memo.resample(&mono, pcm.sample_rate, rate),
                None => crate::dsp::resample(&mono, pcm.sample_rate, rate),
            }
        })
        .collect()
}

/// 16-bit PCM -> xWMA bytes, choosing the format as xWMAEncode does (`None` = 48 kbps).
pub fn encode(pcm: &Pcm, bit_rate: Option<u32>) -> Result<Vec<u8>, String> {
    encode_with(pcm, bit_rate, None)
}

pub fn encode_with(pcm: &Pcm, bit_rate: Option<u32>, memo: Option<&ResampleMemo>) -> Result<Vec<u8>, String> {
    encode_with_scratch(pcm, bit_rate, memo, &mut EncodeScratch::default())
}

#[derive(Default)]
pub struct EncodeScratch {
    windowed: Vec<f32>,
    channels: Vec<Channel>,
}

pub fn encode_with_scratch(
    pcm: &Pcm,
    bit_rate: Option<u32>,
    memo: Option<&ResampleMemo>,
    scratch: &mut EncodeScratch,
) -> Result<Vec<u8>, String> {
    let format: Format = select_format(pcm.sample_rate, pcm.channels, bit_rate)?;
    let input = planar_at(pcm, format.sample_rate, memo);
    let len = input[0].len();
    let enc = encoder(&format, input.len())?;
    let n = enc.p.frame_len;
    let block_bits = enc.block_bits;
    let header_bits = enc.p.superframe_header_bits();
    let max_offset = (1usize << (enc.p.byte_offset_bits + 3)) - 1;

    let mut packer = Packer {
        block_bits: usize::from(format.block_align) * 8,
        header_bits,
        offset_bits: enc.p.byte_offset_bits + 3,
        reset_bits: 2 * block_bits as usize,
        packets: Vec::new(),
        payload: BitWriter::default(),
        has_carry: false,
        carry: 0,
        ends: 0,
        started: 0,
        index: 0,
    };
    let max_carry = max_offset.min(packer.capacity() / 2);
    let target = (f64::from(format.bit_rate) * n as f64 / f64::from(format.sample_rate)
        * packer.capacity() as f64
        / packer.block_bits as f64) as usize;
    let mut bank = 0usize;

    // Decoders emit two frames of priming before sample 0, so the input starts 2N in.
    let frames = 2 + len.div_ceil(n);
    let win = &enc.p.windows[0];
    let mut ends_per_packet = Vec::new();
    let EncodeScratch {
        windowed: x,
        channels: chans,
    } = scratch;
    x.resize(2 * n, 0.0);
    chans.resize_with(input.len(), Channel::default);
    for ch in chans.iter_mut() {
        ch.coefs.resize(n, 0.0);
    }
    let scale = 32768.0 * 2.0 / n as f32;
    for f in 0..frames {
        for (samples, ch) in input.iter().zip(chans.iter_mut()) {
            let half = |index: Option<usize>| {
                let offset = index.map_or(samples.len(), |i| (i * n).min(samples.len()));
                &samples[offset..(offset + n).min(samples.len())]
            };
            let left = half(f.checked_sub(2));
            let right = half(f.checked_sub(1));
            for ((v, &s), &w) in x[..left.len()].iter_mut().zip(left).zip(win) {
                *v = s * w;
            }
            x[left.len()..n].fill(0.0);
            for ((v, &s), &w) in x[n..n + right.len()]
                .iter_mut()
                .zip(right)
                .zip(win.iter().rev())
            {
                *v = s * w;
            }
            x[n + right.len()..].fill(0.0);
            enc.mdct.forward(x, &mut ch.coefs);
            ch.coefs.iter_mut().for_each(|v| *v *= scale);
        }
        if let [l, r] = chans.as_mut_slice() {
            for (a, b) in l.coefs.iter_mut().zip(&mut r.coefs) {
                let (m, s) = ((*a + *b) * 0.5, (*a - *b) * 0.5);
                *a = m;
                *b = s;
            }
        }
        for ch in chans.iter_mut() {
            enc.update_channel(ch);
        }
        let (min_bits, max_bits) = packer.bounds(max_carry);
        let budget = (target + bank).clamp(min_bits, max_bits);
        // xWMAEncode's decoder mis-times a stream whose first frame codes no channel.
        let frame = enc.best_frame(chans, budget, min_bits, f == 0)?;
        bank = (bank + target).saturating_sub(frame.len).min(2 * target);
        ends_per_packet.extend(packer.add(&frame));
    }
    if packer.payload.len > 0 || packer.carry > 0 {
        ends_per_packet.push(packer.close(0) as u32);
    }

    // dpds: decoded bytes after each packet, counted as xWMAEncode does (one frame of priming).
    let bytes_per_sample = 2 * input.len() as u32;
    let mut decoded = 0u64;
    let dpds: Vec<u32> = ends_per_packet
        .iter()
        .map(|&e| {
            decoded += u64::from(e);
            (decoded.saturating_sub(1) * n as u64).min(len as u64) as u32 * bytes_per_sample
        })
        .collect();
    Ok(write(&format, &dpds, &packer.packets))
}

fn read_pcm(path: &Path) -> Result<Pcm, String> {
    let mut reader = hound::WavReader::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let spec = reader.spec();
    let samples = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .map(|s| s.map(|v| (v.clamp(-1.0, 1.0) * 32767.0).round() as i16))
            .collect::<Result<Vec<_>, _>>(),
        hound::SampleFormat::Int => {
            let shift = i32::from(spec.bits_per_sample) - 16;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| if shift >= 0 { (v >> shift) as i16 } else { (v << -shift) as i16 }))
                .collect::<Result<Vec<_>, _>>()
        }
    }
    .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Pcm { sample_rate: spec.sample_rate, channels: spec.channels, samples })
}

/// `.wav` -> `.xwm`; `None` = xWMAEncode's default 48 kbps.
pub fn encode_file(wav: &Path, xwm: &Path, bit_rate: Option<u32>) -> Result<(), String> {
    encode_file_with(wav, xwm, bit_rate, None)
}

pub fn encode_file_with(wav: &Path, xwm: &Path, bit_rate: Option<u32>, memo: Option<&ResampleMemo>) -> Result<(), String> {
    let bytes = encode_with(&read_pcm(wav)?, bit_rate, memo).map_err(|e| format!("{}: {e}", wav.display()))?;
    std::fs::write(xwm, bytes).map_err(|e| format!("{}: {e}", xwm.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_reuse_matches_fresh_encodes_across_stream_formats() {
        let mut scratch = EncodeScratch::default();
        for (channels, sample_rate, samples) in [
            (1, 44_100, 4097),
            (2, 16_000, 1023),
            (3, 44_100, 6),
            (1, 48_000, 1),
            (2, 44_100, 8192),
            (1, 44_100, 0),
        ] {
            let pcm = Pcm {
                channels,
                sample_rate,
                samples: (0..samples).map(|i| (i as i16).wrapping_mul(313)).collect(),
            };
            assert_eq!(
                encode_with_scratch(&pcm, None, None, &mut scratch),
                encode(&pcm, None)
            );
        }
    }

    /// A frame that must reach `min_bits` (it has to spill into the next packet) but whose dense
    /// spectrum leaves no trailing zeros for padding escapes at its best gain.
    #[test]
    fn dense_frame_pads_up_to_the_spill_minimum() {
        let format = select_format(44_100, 1, Some(32_000)).unwrap();
        let p = Params::new(format.sample_rate, 1, codec_bit_rate(&format), flags2(&format)).unwrap();
        let enc = Encoder { mdct: Mdct::new(p.frame_len), block_bits: p.block_size_bits(), p };
        let mut seed = 7u32;
        let coefs: Vec<f32> = (0..enc.p.frame_len)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                f32::from((seed >> 16) as i16)
            })
            .collect();
        let chans = [enc.channel(coefs)];
        let natural = enc.best_frame(&chans, 8_000, 0, false).unwrap().len;
        let min_bits = natural + 25;
        assert!(enc.best_frame(&chans, min_bits, min_bits, false).unwrap().len >= min_bits);
    }
}
