//! WMAv2 parameters, bit I/O, VLCs and MDCT shared by the decoder and encoder.
//! Ported from FFmpeg libavcodec/wma.c (LGPL-2.1-or-later).

use std::collections::HashMap;
use std::f64::consts::PI;
use std::sync::Arc;

use rustdct::{Dct4, DctPlanner};

use super::tables::*;

pub const BLOCK_MIN_BITS: usize = 7;
pub const NOISE_TAB_SIZE: usize = 8192;
pub const HIGH_BAND_MAX_SIZE: usize = 16;

const CRITICAL_FREQS: [i64; 25] = [
    100, 200, 300, 400, 510, 630, 770, 920, 1080, 1270, 1480, 1720, 2000, 2320, 2700, 3150, 3700, 4400, 5300, 6400,
    7700, 9500, 12000, 15500, 24500,
];

pub struct Params {
    pub channels: usize,
    pub frame_len_bits: usize,
    pub frame_len: usize,
    pub nb_block_sizes: usize,
    pub use_noise_coding: bool,
    pub byte_offset_bits: u32,
    pub exponent_bands: Vec<Vec<usize>>,
    pub coefs_end: Vec<usize>,
    pub high_band_start: Vec<usize>,
    pub exponent_high_bands: Vec<Vec<usize>>,
    pub windows: Vec<Vec<f32>>,
    pub noise_table: Vec<f32>,
    pub noise_mult: f32,
    pub coef: [CoefTable; 2],
    pub exp_vlc: Vlc,
    pub hgain_vlc: Vlc,
}

pub struct CoefTable {
    pub codes: &'static [u32],
    pub bits: &'static [u8],
    pub levels: &'static [u16],
    pub run: Vec<u16>,
    pub level: Vec<u16>,
    pub int: Vec<u16>,
    pub vlc: Vlc,
}

impl CoefTable {
    fn new(codes: &'static [u32], bits: &'static [u8], levels: &'static [u16]) -> Self {
        let n = codes.len();
        let (mut run, mut level, mut int) = (vec![0; n], vec![0; n], Vec::new());
        let (mut i, mut lvl) = (2, 1);
        for &count in levels {
            if i >= n {
                break;
            }
            int.push(i as u16);
            for j in 0..count {
                run[i] = j;
                level[i] = lvl;
                i += 1;
            }
            lvl += 1;
        }
        let vlc = Vlc::new(codes.iter().zip(bits).enumerate().map(|(s, (&c, &b))| (c, b, s as i32)));
        Self { codes, bits, levels, run, level, int, vlc }
    }
}

fn coef_table(index: usize) -> CoefTable {
    match index {
        0 => CoefTable::new(&COEF0_HUFFCODES, &COEF0_HUFFBITS, &LEVELS0),
        1 => CoefTable::new(&COEF1_HUFFCODES, &COEF1_HUFFBITS, &LEVELS1),
        2 => CoefTable::new(&COEF2_HUFFCODES, &COEF2_HUFFBITS, &LEVELS2),
        3 => CoefTable::new(&COEF3_HUFFCODES, &COEF3_HUFFBITS, &LEVELS3),
        4 => CoefTable::new(&COEF4_HUFFCODES, &COEF4_HUFFBITS, &LEVELS4),
        _ => CoefTable::new(&COEF5_HUFFCODES, &COEF5_HUFFBITS, &LEVELS5),
    }
}

impl Params {
    pub fn new(sample_rate: u32, channels: usize, bit_rate: u32, flags2: u32) -> Result<Self, String> {
        if !(1..=50_000).contains(&sample_rate) || !(1..=2).contains(&channels) || bit_rate == 0 {
            return Err(format!("unsupported WMA stream: {sample_rate} Hz, {channels} channels, {bit_rate} bps"));
        }
        let rate = sample_rate as i64;
        let frame_len_bits = if sample_rate <= 16_000 {
            9
        } else if sample_rate <= 22_050 {
            10
        } else {
            11
        };
        let frame_len = 1usize << frame_len_bits;
        let mut nb = ((flags2 >> 3) & 3) as usize + 1;
        if bit_rate as usize / channels >= 32_000 {
            nb += 2;
        }
        let nb_block_sizes = nb.min(frame_len_bits - BLOCK_MIN_BITS) + 1;

        let mut use_noise_coding = true;
        let mut high_freq = sample_rate as f32 * 0.5;
        let sample_rate1 = match sample_rate {
            r if r >= 44_100 => 44_100,
            r if r >= 22_050 => 22_050,
            r if r >= 16_000 => 16_000,
            r if r >= 11_025 => 11_025,
            r if r >= 8_000 => 8_000,
            r => r,
        };
        let bps = bit_rate as f32 / (channels as f32 * sample_rate as f32);
        let byte_offset_bits = ((bps * frame_len as f32 / 8.0 + 0.5) as i32).max(1).ilog2() + 2;
        let bps1 = if channels == 2 { bps * 1.6 } else { bps };
        match sample_rate1 {
            44_100 => {
                if bps1 >= 0.61 {
                    use_noise_coding = false;
                } else {
                    high_freq *= 0.4;
                }
            }
            22_050 => {
                if bps1 >= 1.16 {
                    use_noise_coding = false;
                } else if bps1 >= 0.72 {
                    high_freq *= 0.7;
                } else {
                    high_freq *= 0.6;
                }
            }
            16_000 => high_freq *= if bps > 0.5 { 0.5 } else { 0.3 },
            11_025 => high_freq *= 0.7,
            8_000 => {
                if bps <= 0.625 {
                    high_freq *= 0.5;
                } else if bps > 0.75 {
                    use_noise_coding = false;
                } else {
                    high_freq *= 0.65;
                }
            }
            _ => high_freq *= if bps >= 0.8 { 0.75 } else if bps >= 0.6 { 0.6 } else { 0.5 },
        }

        let mut exponent_bands = Vec::new();
        let (mut coefs_end, mut high_band_start, mut exponent_high_bands) = (Vec::new(), Vec::new(), Vec::new());
        for k in 0..nb_block_sizes {
            let block_len = (frame_len >> k) as i64;
            let a = frame_len_bits - BLOCK_MIN_BITS - k;
            let table = (a < 3)
                .then(|| match sample_rate {
                    r if r >= 44_100 => Some(EXPONENT_BAND_44100[a]),
                    r if r >= 32_000 => Some(EXPONENT_BAND_32000[a]),
                    r if r >= 22_050 => Some(EXPONENT_BAND_22050[a]),
                    _ => None,
                })
                .flatten();
            let bands: Vec<usize> = match table {
                Some(t) => t[1..=t[0] as usize].iter().map(|&b| b as usize).collect(),
                None => {
                    let (mut bands, mut lpos) = (Vec::new(), 0);
                    for &f in &CRITICAL_FREQS {
                        let pos = ((((block_len * 2 * f) + (rate << 1)) / (4 * rate)) << 2).min(block_len);
                        if pos > lpos {
                            bands.push((pos - lpos) as usize);
                        }
                        if pos >= block_len {
                            break;
                        }
                        lpos = pos;
                    }
                    bands
                }
            };
            let end = (frame_len - frame_len * 9 / 100) >> k;
            let hstart = ((block_len as f32 * 2.0 * high_freq) / sample_rate as f32 + 0.5) as usize;
            let mut high = Vec::new();
            let mut pos = 0;
            for &b in &bands {
                let start = pos.max(hstart);
                pos += b;
                let stop = pos.min(end);
                if stop > start {
                    high.push(stop - start);
                }
            }
            exponent_bands.push(bands);
            coefs_end.push(end);
            high_band_start.push(hstart);
            exponent_high_bands.push(high);
        }

        let windows = (0..nb_block_sizes)
            .map(|k| {
                let n = frame_len >> k;
                (0..n).map(|i| ((i as f64 + 0.5) * (PI / (2.0 * n as f64))).sin() as f32).collect()
            })
            .collect();

        let noise_mult = 0.02_f32;
        let norm = (1.0 / (1u64 << 31) as f64 * 3f64.sqrt() * noise_mult as f64) as f32;
        let mut seed: u32 = 1;
        let noise_table = (0..NOISE_TAB_SIZE)
            .map(|_| {
                seed = seed.wrapping_mul(314_159).wrapping_add(1);
                seed as i32 as f32 * norm
            })
            .collect();

        let mut table = 2;
        if sample_rate >= 32_000 {
            if bps1 < 0.72 {
                table = 0;
            } else if bps1 < 1.16 {
                table = 1;
            }
        }
        let exp_vlc = Vlc::new(EXP_HUFFCODES.iter().zip(&EXP_HUFFBITS).enumerate().map(|(s, (&c, &b))| (c, b, s as i32)));
        let hgain_vlc = Vlc::from_lengths(HGAIN_HUFFTAB.iter().map(|&(sym, len)| (len, sym - 18)));

        Ok(Self {
            channels,
            frame_len_bits,
            frame_len,
            nb_block_sizes,
            use_noise_coding,
            byte_offset_bits,
            exponent_bands,
            coefs_end,
            high_band_start,
            exponent_high_bands,
            windows,
            noise_table,
            noise_mult,
            coef: [coef_table(table * 2), coef_table(table * 2 + 1)],
            exp_vlc,
            hgain_vlc,
        })
    }

    pub fn block_size_bits(&self) -> u32 {
        (self.nb_block_sizes - 1).max(1).ilog2() + 1
    }

    pub fn superframe_header_bits(&self) -> usize {
        8 + self.byte_offset_bits as usize + 3
    }
}

pub fn total_gain_to_bits(total_gain: i32) -> u32 {
    match total_gain {
        g if g < 15 => 13,
        g if g < 32 => 12,
        g if g < 40 => 11,
        g if g < 45 => 10,
        _ => 9,
    }
}

const VLC_BITS: u32 = 9;

pub struct Vlc {
    short: Vec<(i32, u8)>,
    long: HashMap<(u8, u32), i32>,
    max_len: u8,
}

impl Vlc {
    fn new(codes: impl Iterator<Item = (u32, u8, i32)>) -> Self {
        let mut vlc = Self { short: vec![(0, 0); 1 << VLC_BITS], long: HashMap::new(), max_len: 0 };
        for (code, len, sym) in codes.filter(|c| c.1 > 0) {
            vlc.max_len = vlc.max_len.max(len);
            if u32::from(len) <= VLC_BITS {
                let base = (code << (VLC_BITS - u32::from(len))) as usize;
                for e in &mut vlc.short[base..base + (1 << (VLC_BITS - u32::from(len)))] {
                    *e = (sym, len);
                }
            } else {
                vlc.long.insert((len, code), sym);
            }
        }
        vlc
    }

    /// Codes assigned in listed order, as FFmpeg's `ff_vlc_init_from_lengths`.
    fn from_lengths(entries: impl Iterator<Item = (u8, i32)>) -> Self {
        let mut code: u64 = 0;
        let mut codes = Vec::new();
        for (len, sym) in entries {
            codes.push(((code >> (32 - len)) as u32, len, sym));
            code += 1u64 << (32 - len);
        }
        Self::new(codes.into_iter())
    }

    pub fn decode(&self, r: &mut BitReader) -> Option<i32> {
        let (sym, len) = self.short[r.peek(VLC_BITS) as usize];
        if len > 0 {
            r.skip(u32::from(len));
            return Some(sym);
        }
        for len in (VLC_BITS as u8 + 1)..=self.max_len {
            if let Some(&sym) = self.long.get(&(len, r.peek(u32::from(len)))) {
                r.skip(u32::from(len));
                return Some(sym);
            }
        }
        None
    }
}

/// MSB-first reader; reads past the data return zeros, as FFmpeg's padded buffers do.
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    end: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8], bits: usize) -> Self {
        Self { data, pos: 0, end: bits }
    }

    pub fn peek(&self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let byte = self.pos >> 3;
        let mut v: u64 = 0;
        for i in 0..5 {
            v = (v << 8) | u64::from(self.data.get(byte + i).copied().unwrap_or(0));
        }
        (((v << (self.pos & 7)) & ((1 << 40) - 1)) >> (40 - n)) as u32
    }

    pub fn skip(&mut self, n: u32) {
        self.pos += n as usize;
    }

    pub fn read(&mut self, n: u32) -> u32 {
        let v = self.peek(n);
        self.skip(n);
        v
    }

    pub fn bit(&mut self) -> bool {
        self.read(1) != 0
    }

    pub fn left(&self) -> isize {
        self.end as isize - self.pos as isize
    }

    pub fn position(&self) -> usize {
        self.pos
    }
}

#[derive(Default, Clone)]
pub struct BitWriter {
    pub bytes: Vec<u8>,
    pub len: usize,
}

impl BitWriter {
    /// Appends the low `n` (at most 32) bits of `value`, the highest first.
    pub fn put(&mut self, n: u32, value: u32) {
        if n == 0 {
            return;
        }
        let used = (self.len % 8) as u32;
        // The bits, placed after the `used` ones of the last byte: 39 at most, so 5 bytes.
        let bits = ((u64::from(value) & ((1 << n) - 1)) << (64 - used - n)).to_be_bytes();
        let bytes = (used + n).div_ceil(8) as usize;
        if used == 0 {
            self.bytes.extend_from_slice(&bits[..bytes]);
        } else {
            *self.bytes.last_mut().unwrap() |= bits[0];
            self.bytes.extend_from_slice(&bits[1..bytes]);
        }
        self.len += n as usize;
    }

    pub fn push(&mut self, bit: bool) {
        if self.len.is_multiple_of(8) {
            self.bytes.push(0);
        }
        if bit {
            *self.bytes.last_mut().unwrap() |= 0x80 >> (self.len % 8);
        }
        self.len += 1;
    }

    pub fn append(&mut self, other: &BitWriter, from: usize, to: usize) {
        let mut at = from;
        while at < to {
            // 24 bits a step: they lie within the 4 bytes from the one `at` is in.
            let take = (to - at).min(24);
            let rest = &other.bytes[at / 8..];
            let mut window = [0; 4];
            window[..rest.len().min(4)].copy_from_slice(&rest[..rest.len().min(4)]);
            self.put(take as u32, (u32::from_be_bytes(window) << (at % 8)) >> (32 - take));
            at += take;
        }
    }
}

/// MDCT pair over N coefficients / 2N samples through a DCT-IV, negated as FFmpeg's is.
pub struct Mdct {
    n: usize,
    dct: Arc<dyn Dct4<f32>>,
}

impl Mdct {
    pub fn new(n: usize) -> Self {
        Self { n, dct: DctPlanner::new().plan_dct4(n) }
    }

    pub fn forward(&self, x: &[f32], out: &mut [f32]) {
        let (n, h) = (self.n, self.n / 2);
        for m in 0..h {
            out[m] = -x[m + 3 * h] - x[3 * h - 1 - m];
            out[h + m] = x[m] - x[n - 1 - m];
        }
        self.dct.process_dct4(&mut out[..n]);
        for c in &mut out[..n] {
            *c = -*c;
        }
    }

    pub fn inverse(&self, coefs: &[f32], out: &mut [f32], scale: f32) {
        let (n, h) = (self.n, self.n / 2);
        let mut v = coefs[..n].to_vec();
        self.dct.process_dct4(&mut v);
        let scale = -scale;
        for i in 0..h {
            out[i] = v[h + i] * scale;
            out[n + h + i] = -v[i] * scale;
        }
        for i in 0..n {
            out[h + i] = -v[n - 1 - i] * scale;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mdct_pair_reconstructs_with_sine_window_overlap() {
        let n = 64;
        let mdct = Mdct::new(n);
        let win: Vec<f32> = (0..n).map(|i| ((i as f64 + 0.5) * PI / (2.0 * n as f64)).sin() as f32).collect();
        let signal: Vec<f32> = (0..4 * n).map(|i| ((i * 7 % 13) as f32 - 6.0) / 6.0).collect();
        let mut out = vec![0.0; 4 * n];
        for b in 0..3 {
            let mut x: Vec<f32> = signal[b * n..b * n + 2 * n].to_vec();
            for i in 0..n {
                x[i] *= win[i];
                x[n + i] *= win[n - 1 - i];
            }
            let mut c = vec![0.0; n];
            mdct.forward(&x, &mut c);
            let mut y = vec![0.0; 2 * n];
            mdct.inverse(&c, &mut y, 2.0 / n as f32);
            for i in 0..n {
                out[b * n + i] += y[i] * win[i];
                out[b * n + n + i] += y[n + i] * win[n - 1 - i];
            }
        }
        for i in n..3 * n {
            assert!((out[i] - signal[i]).abs() < 1e-4, "{i}: {} vs {}", out[i], signal[i]);
        }
    }

    #[test]
    fn put_and_append_write_what_single_bit_pushes_write() {
        let mut seed = 1u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            seed >> 8
        };
        let (mut put, mut pushed) = (BitWriter::default(), BitWriter::default());
        for _ in 0..2000 {
            let (n, value) = (next() % 33, next() << 8 | next() & 0xFF);
            put.put(n, value);
            for i in (0..n).rev() {
                pushed.push((value >> i) & 1 != 0);
            }
        }
        assert_eq!((&put.bytes, put.len), (&pushed.bytes, pushed.len));
        let (mut appended, mut copied) = (BitWriter::default(), BitWriter::default());
        for _ in 0..200 {
            let (a, b) = (next() as usize % put.len, next() as usize % put.len);
            appended.append(&put, a.min(b), a.max(b));
            for i in a.min(b)..a.max(b) {
                copied.push(pushed.bytes[i / 8] & (0x80 >> (i % 8)) != 0);
            }
        }
        assert_eq!((&appended.bytes, appended.len), (&copied.bytes, copied.len));
    }

}
