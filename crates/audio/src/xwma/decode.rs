//! WMAv2 decoder for xWMA packets. Ported from FFmpeg libavcodec/wmadec.c (LGPL-2.1-or-later).

use super::codec::{total_gain_to_bits, BitReader, Mdct, Params, HIGH_BAND_MAX_SIZE, NOISE_TAB_SIZE};

pub struct Decoder {
    p: Params,
    mdct: Vec<Mdct>,
    reset_block_lengths: bool,
    block_len_bits: usize,
    next_block_len_bits: usize,
    prev_block_len_bits: usize,
    block_len: usize,
    block_pos: usize,
    ms_stereo: bool,
    channel_coded: [bool; 2],
    exponents_bsize: [usize; 2],
    exponents: [Vec<f32>; 2],
    exponents_initialized: [bool; 2],
    max_exponent: [f32; 2],
    high_band_coded: [[bool; HIGH_BAND_MAX_SIZE]; 2],
    high_band_values: [[i32; HIGH_BAND_MAX_SIZE]; 2],
    coefs1: [Vec<f32>; 2],
    coefs: [Vec<f32>; 2],
    output: Vec<f32>,
    frame_out: [Vec<f32>; 2],
    noise_index: usize,
    last_superframe: Vec<u8>,
    last_superframe_len: usize,
    last_bitoffset: usize,
}

const MAX_CODED_SUPERFRAME_SIZE: usize = 32768;
const PADDING: usize = 64;

fn pow_tab(e: i32) -> f32 {
    10f64.powf(f64::from(e) / 16.0) as f32
}

impl Decoder {
    pub fn new(p: Params) -> Self {
        let fl = p.frame_len;
        let mdct = (0..p.nb_block_sizes).map(|k| Mdct::new(fl >> k)).collect();
        let fb = p.frame_len_bits;
        Self {
            p,
            mdct,
            reset_block_lengths: true,
            block_len_bits: fb,
            next_block_len_bits: fb,
            prev_block_len_bits: fb,
            block_len: fl,
            block_pos: 0,
            ms_stereo: false,
            channel_coded: [false; 2],
            exponents_bsize: [0; 2],
            exponents: [vec![0.0; fl], vec![0.0; fl]],
            exponents_initialized: [false; 2],
            max_exponent: [1.0; 2],
            high_band_coded: [[false; HIGH_BAND_MAX_SIZE]; 2],
            high_band_values: [[0; HIGH_BAND_MAX_SIZE]; 2],
            coefs1: [vec![0.0; fl], vec![0.0; fl]],
            coefs: [vec![0.0; fl], vec![0.0; fl]],
            output: vec![0.0; fl * 2],
            frame_out: [vec![0.0; fl * 2], vec![0.0; fl * 2]],
            noise_index: 0,
            last_superframe: vec![0; MAX_CODED_SUPERFRAME_SIZE + PADDING],
            last_superframe_len: 0,
            last_bitoffset: 0,
        }
    }

    pub fn frame_len(&self) -> usize {
        self.p.frame_len
    }

    fn next_noise(&mut self) -> f32 {
        let v = self.p.noise_table[self.noise_index];
        self.noise_index = (self.noise_index + 1) & (NOISE_TAB_SIZE - 1);
        v
    }

    fn decode_exp_vlc(&mut self, r: &mut BitReader, ch: usize) -> Result<(), String> {
        let bsize = self.p.frame_len_bits - self.block_len_bits;
        let mut last_exp = 36;
        let mut max_scale = 0.0f32;
        let (mut q, mut band) = (0, 0);
        while q < self.block_len {
            let code = self.p.exp_vlc.decode(r).ok_or("bad exponent code")?;
            last_exp += code - 60;
            if !(-60..96).contains(&last_exp) {
                return Err(format!("exponent out of range: {last_exp}"));
            }
            let v = pow_tab(last_exp);
            max_scale = max_scale.max(v);
            let n = self.p.exponent_bands[bsize][band];
            band += 1;
            let end = (q + n).min(self.block_len);
            self.exponents[ch][q..end].fill(v);
            q += n;
        }
        self.max_exponent[ch] = max_scale;
        Ok(())
    }

    fn window(&mut self, ch: usize, index: usize) {
        let out = &mut self.frame_out[ch][index..];
        let inp = &self.output;
        let bl = self.block_len;
        let fb = self.p.frame_len_bits;
        if self.block_len_bits <= self.prev_block_len_bits {
            let w = &self.p.windows[fb - self.block_len_bits];
            for i in 0..bl {
                out[i] += inp[i] * w[i];
            }
        } else {
            let pbl = 1 << self.prev_block_len_bits;
            let n = (bl - pbl) / 2;
            let w = &self.p.windows[fb - self.prev_block_len_bits];
            for i in 0..pbl {
                out[n + i] += inp[n + i] * w[i];
            }
            out[n + pbl..n + pbl + n].copy_from_slice(&inp[n + pbl..n + pbl + n]);
        }
        let (out, inp) = (&mut out[bl..], &inp[bl..]);
        if self.block_len_bits <= self.next_block_len_bits {
            let w = &self.p.windows[fb - self.block_len_bits];
            for i in 0..bl {
                out[i] = inp[i] * w[bl - 1 - i];
            }
        } else {
            let nbl = 1 << self.next_block_len_bits;
            let n = (bl - nbl) / 2;
            let w = &self.p.windows[fb - self.next_block_len_bits];
            out[..n].copy_from_slice(&inp[..n]);
            for i in 0..nbl {
                out[n + i] = inp[n + i] * w[nbl - 1 - i];
            }
            out[n + nbl..n + nbl + n].fill(0.0);
        }
    }

    fn block_size(&self, r: &mut BitReader, n: u32) -> Result<usize, String> {
        let v = r.read(n) as usize;
        if v >= self.p.nb_block_sizes {
            return Err(format!("block size index {v} out of range"));
        }
        Ok(self.p.frame_len_bits - v)
    }

    /// True when the block ends its frame.
    fn decode_block(&mut self, r: &mut BitReader) -> Result<bool, String> {
        let channels = self.p.channels;
        let n = self.p.block_size_bits();
        if self.reset_block_lengths {
            self.reset_block_lengths = false;
            self.prev_block_len_bits = self.block_size(r, n)?;
            self.block_len_bits = self.block_size(r, n)?;
        } else {
            self.prev_block_len_bits = self.block_len_bits;
            self.block_len_bits = self.next_block_len_bits;
        }
        self.next_block_len_bits = self.block_size(r, n)?;
        self.block_len = 1 << self.block_len_bits;        if self.block_pos + self.block_len > self.p.frame_len {
            return Err("frame_len overflow".into());
        }
        if channels == 2 {
            self.ms_stereo = r.bit();
        }
        let mut any = false;
        for ch in 0..channels {
            self.channel_coded[ch] = r.bit();
            any |= self.channel_coded[ch];
        }
        let bsize = self.p.frame_len_bits - self.block_len_bits;
        if any {
            self.decode_coefs(r, bsize)?;
        }

        let n4 = self.block_len / 2;
        for ch in 0..channels {
            if self.channel_coded[ch] {
                let mut out = std::mem::take(&mut self.output);
                self.mdct[bsize].inverse(&self.coefs[ch][..self.block_len], &mut out, 1.0 / 32768.0);
                self.output = out;
            } else if !(self.ms_stereo && ch == 1) {
                self.output.fill(0.0);
            }
            let index = self.p.frame_len / 2 + self.block_pos - n4;
            self.window(ch, index);
        }
        self.block_pos += self.block_len;
        Ok(self.block_pos >= self.p.frame_len)
    }

    fn decode_coefs(&mut self, r: &mut BitReader, bsize: usize) -> Result<(), String> {
        let channels = self.p.channels;
        let mut total_gain = 1;
        loop {
            if r.left() < 7 {
                return Err("total_gain overread".into());
            }
            let a = r.read(7) as i32;
            total_gain += a;
            if a != 127 {
                break;
            }
        }
        let coef_nb_bits = total_gain_to_bits(total_gain);
        let coded = self.channel_coded;
        let n = self.p.coefs_end[bsize];
        let mut nb_coefs = [n; 2];
        let high_bands = self.p.exponent_high_bands[bsize].clone();

        if self.p.use_noise_coding {
            for ch in (0..channels).filter(|&c| coded[c]) {
                for (i, &width) in high_bands.iter().enumerate() {
                    let a = r.bit();
                    self.high_band_coded[ch][i] = a;
                    if a {
                        nb_coefs[ch] -= width;
                    }
                }
            }
            for ch in (0..channels).filter(|&c| coded[c]) {
                let mut val: Option<i32> = None;
                for i in 0..high_bands.len() {
                    if self.high_band_coded[ch][i] {
                        let v = match val {
                            None => r.read(7) as i32 - 19,
                            Some(v) => v + self.p.hgain_vlc.decode(r).ok_or("bad hgain code")?,
                        };
                        val = Some(v);
                        self.high_band_values[ch][i] = v;
                    }
                }
            }
        }

        if self.block_len_bits == self.p.frame_len_bits || r.bit() {
            for ch in (0..channels).filter(|&c| coded[c]) {
                self.decode_exp_vlc(r, ch)?;
                self.exponents_bsize[ch] = bsize;
                self.exponents_initialized[ch] = true;
            }
        }
        for ch in 0..channels {
            if self.channel_coded[ch] && !self.exponents_initialized[ch] {
                return Err("exponents not initialized".into());
            }
        }

        for ch in (0..channels).filter(|&c| coded[c]) {
            let tindex = usize::from(ch == 1 && self.ms_stereo);
            self.coefs1[ch][..self.block_len].fill(0.0);
            self.run_level_decode(r, ch, tindex, nb_coefs[ch], coef_nb_bits)?;
        }

        let mdct_norm = 1.0 / (self.block_len / 2) as f32;
        for ch in (0..channels).filter(|&c| coded[c]) {
            self.dequantize(ch, bsize, total_gain, mdct_norm, &high_bands);
        }

        if self.ms_stereo && self.channel_coded[1] {
            if !self.channel_coded[0] {
                self.coefs[0][..self.block_len].fill(0.0);
                self.channel_coded[0] = true;
            }
            let [c0, c1] = &mut self.coefs;
            for i in 0..self.block_len {
                let (a, b) = (c0[i], c1[i]);
                c0[i] = a + b;
                c1[i] = a - b;
            }
        }
        Ok(())
    }

    fn run_level_decode(&mut self, r: &mut BitReader, ch: usize, t: usize, num_coefs: usize, coef_nb_bits: u32) -> Result<(), String> {
        let mask = self.block_len - 1;
        let table = &self.p.coef[t];
        let ptr = &mut self.coefs1[ch];
        let mut offset = 0;
        while offset < num_coefs {
            let code = table.vlc.decode(r).ok_or("bad coefficient code")? as usize;
            if code > 1 {
                offset += table.run[code] as usize;
                let level = f32::from(table.level[code]);
                ptr[offset & mask] = if r.bit() { level } else { -level };
            } else if code == 1 {
                break;
            } else {
                let level = r.read(coef_nb_bits) as f32;
                offset += r.read(self.p.frame_len_bits as u32) as usize;
                ptr[offset & mask] = if r.bit() { level } else { -level };
            }
            offset += 1;
        }
        if offset > num_coefs {
            return Err(format!("spectral RLE overflow ({offset} > {num_coefs})"));
        }
        Ok(())
    }

    fn dequantize(&mut self, ch: usize, bsize: usize, total_gain: i32, mdct_norm: f32, high_bands: &[usize]) {
        let esize = self.exponents_bsize[ch];
        let exp_at = |i: usize| (i << bsize) >> esize;
        let mult = 10f64.powf(f64::from(total_gain) * 0.05) as f32 / self.max_exponent[ch] * mdct_norm;
        let exponents = std::mem::take(&mut self.exponents[ch]);
        let coefs1 = std::mem::take(&mut self.coefs1[ch]);
        let mut coefs = std::mem::take(&mut self.coefs[ch]);
        let mut out = 0;
        if self.p.use_noise_coding {
            let hstart = self.p.high_band_start[bsize];
            let mut exp_power = [0.0f32; HIGH_BAND_MAX_SIZE];
            let mut last_high_band = 0;
            let mut e = exp_at(hstart);
            for (j, &n) in high_bands.iter().enumerate() {
                if self.high_band_coded[ch][j] {
                    let e2: f32 = (0..n).map(|i| exponents[e + exp_at(i)].powi(2)).sum();
                    exp_power[j] = e2 / n as f32;
                    last_high_band = j;
                }
                e += exp_at(n);
            }
            let mut e = 0;
            let mut c1 = 0;
            for j in -1..high_bands.len() as isize {
                let n = if j < 0 { hstart } else { high_bands[j as usize] };
                if j >= 0 && self.high_band_coded[ch][j as usize] {
                    let j = j as usize;
                    let mut m1 = (exp_power[j] / exp_power[last_high_band]).sqrt();
                    m1 *= 10f64.powf(f64::from(self.high_band_values[ch][j]) * 0.05) as f32;
                    m1 /= self.max_exponent[ch] * self.p.noise_mult;
                    m1 *= mdct_norm;
                    for i in 0..n {
                        let noise = self.next_noise();
                        coefs[out] = noise * exponents[e + exp_at(i)] * m1;
                        out += 1;
                    }
                } else {
                    for i in 0..n {
                        let noise = self.next_noise();
                        coefs[out] = (coefs1[c1] + noise) * exponents[e + exp_at(i)] * mult;
                        c1 += 1;
                        out += 1;
                    }
                }
                e += exp_at(n);
            }
            let n = self.block_len - self.p.coefs_end[bsize];
            let m1 = mult * exponents[(e as isize + ((-(1isize << bsize)) >> esize)) as usize];
            for _ in 0..n {
                coefs[out] = self.next_noise() * m1;
                out += 1;
            }
        } else {
            let n = self.p.coefs_end[bsize];
            for i in 0..n {
                coefs[i] = coefs1[i] * exponents[exp_at(i)] * mult;
            }
            coefs[n..self.block_len].fill(0.0);
        }
        self.exponents[ch] = exponents;
        self.coefs1[ch] = coefs1;
        self.coefs[ch] = coefs;
    }

    fn decode_frame(&mut self, r: &mut BitReader, out: &mut [Vec<f32>]) -> Result<(), String> {
        self.block_pos = 0;
        while !self.decode_block(r)? {}
        let fl = self.p.frame_len;
        for (ch, samples) in out.iter_mut().enumerate().take(self.p.channels) {
            samples.extend_from_slice(&self.frame_out[ch][..fl]);
            self.frame_out[ch].copy_within(fl..2 * fl, 0);
        }
        Ok(())
    }

    /// Decode one block_align-sized packet, appending planar samples (1.0 = full scale).
    /// Returns the number of frames decoded.
    pub fn decode_packet(&mut self, buf: &[u8], out: &mut [Vec<f32>]) -> Result<usize, String> {
        let result = self.decode_packet_inner(buf, out);
        if result.is_err() {
            self.last_superframe_len = 0;
        }
        result
    }

    fn decode_packet_inner(&mut self, buf: &[u8], out: &mut [Vec<f32>]) -> Result<usize, String> {
        let buf_size = buf.len();
        let mut r = BitReader::new(buf, buf_size * 8);
        r.skip(4);
        let field = r.read(4) as i32;
        let mut nb_frames = field - i32::from(self.last_superframe_len == 0);
        if nb_frames <= 0 {
            if nb_frames < 0 || r.left() <= 8 {
                return Err(format!("nb_frames is {nb_frames}"));
            }
            if self.last_superframe_len + buf_size - 1 > MAX_CODED_SUPERFRAME_SIZE {
                return Err("superframe too large".into());
            }
            let start = self.last_superframe_len;
            for i in 0..buf_size - 1 {
                self.last_superframe[start + i] = r.read(8) as u8;
            }
            self.last_superframe_len += buf_size - 1;
            return Ok(0);
        }
        let mut decoded = 0;
        let header = self.p.superframe_header_bits();
        let bit_offset = r.read(self.p.byte_offset_bits + 3) as usize;        if bit_offset as isize > r.left() {
            return Err(format!("invalid bit offset {bit_offset}"));
        }
        if self.last_superframe_len > 0 {
            if self.last_superframe_len + bit_offset.div_ceil(8) > MAX_CODED_SUPERFRAME_SIZE {
                return Err("superframe too large".into());
            }
            let mut q = self.last_superframe_len;
            let mut len = bit_offset;
            while len > 7 {
                self.last_superframe[q] = r.read(8) as u8;
                q += 1;
                len -= 8;
            }
            if len > 0 {
                self.last_superframe[q] = (r.read(len as u32) << (8 - len)) as u8;
                q += 1;
            }
            self.last_superframe[q..q + PADDING].fill(0);
            let carried = std::mem::take(&mut self.last_superframe);
            let mut cr = BitReader::new(&carried, self.last_superframe_len * 8 + bit_offset);
            cr.skip(self.last_bitoffset as u32);
            let res = self.decode_frame(&mut cr, out);
            self.last_superframe = carried;
            res?;
            decoded += 1;
            nb_frames -= 1;
        }

        let pos = bit_offset + header;
        if pos > buf_size * 8 {
            return Err("bit offset past packet".into());
        }
        let mut r = BitReader::new(&buf[pos >> 3..], (buf_size - (pos >> 3)) * 8);
        r.skip((pos & 7) as u32);
        self.reset_block_lengths = true;
        for _ in 0..nb_frames {
            self.decode_frame(&mut r, out)?;
            decoded += 1;
        }
        let pos = r.position() + (pos & !7);
        self.last_bitoffset = pos & 7;
        let start = pos >> 3;
        if start > buf_size {
            return Err("frame overran packet".into());
        }
        self.last_superframe_len = buf_size - start;
        self.last_superframe[..buf_size - start].copy_from_slice(&buf[start..]);
        Ok(decoded)
    }

    pub fn flush(&mut self, out: &mut [Vec<f32>]) {
        // xWMAEncode ends a stream with a frame left whole in the last packet's carry.
        if self.last_superframe_len > 0 {
            let carried = std::mem::take(&mut self.last_superframe);
            let mut r = BitReader::new(&carried, self.last_superframe_len * 8);
            r.skip(self.last_bitoffset as u32);
            let saved = self.frame_out.clone();
            let mut tail = vec![Vec::new(); out.len()];
            match self.decode_frame(&mut r, &mut tail) {
                Ok(()) => out.iter_mut().zip(tail).for_each(|(o, t)| o.extend(t)),
                Err(_) => self.frame_out = saved,
            }
            self.last_superframe = carried;
            self.last_superframe_len = 0;
        }
        let fl = self.p.frame_len;
        for (ch, samples) in out.iter_mut().enumerate().take(self.p.channels) {
            samples.extend_from_slice(&self.frame_out[ch][..fl]);
        }
    }
}
