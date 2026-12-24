//! SWF primitive types and the bit-level reader/writer. Coordinates are twips
//! (1 pixel = 20 twips).

pub type Res<T> = Result<T, String>;

pub const TWIPS_PER_PIXEL: i64 = 20;

pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_pos: u32,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit_pos: 0,
        }
    }

    pub fn read_ubits(&mut self, n: u32) -> Res<i64> {
        let mut result: i64 = 0;
        for _ in 0..n {
            let byte = *self.data.get(self.pos).ok_or("SWF bit read past end of data")?;
            let bit = (byte >> (7 - self.bit_pos)) & 1;
            result = (result << 1) | bit as i64;
            self.bit_pos += 1;
            if self.bit_pos == 8 {
                self.bit_pos = 0;
                self.pos += 1;
            }
        }
        Ok(result)
    }

    pub fn read_sbits(&mut self, n: u32) -> Res<i64> {
        if n == 0 {
            return Ok(0);
        }
        let v = self.read_ubits(n)?;
        Ok(if v >= 1 << (n - 1) { v - (1 << n) } else { v })
    }

    pub fn read_fbits(&mut self, n: u32) -> Res<f64> {
        Ok(self.read_sbits(n)? as f64 / 65536.0)
    }

    pub fn align(&mut self) {
        if self.bit_pos != 0 {
            self.bit_pos = 0;
            self.pos += 1;
        }
    }

    fn take(&mut self, n: usize) -> Res<&'a [u8]> {
        self.align();
        let end = self.pos + n;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or("SWF read past end of data")?;
        self.pos = end;
        Ok(slice)
    }

    pub fn read_ui8(&mut self) -> Res<i64> {
        Ok(self.take(1)?[0] as i64)
    }

    pub fn read_ui16(&mut self) -> Res<i64> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]) as i64)
    }

    pub fn read_si16(&mut self) -> Res<i64> {
        let b = self.take(2)?;
        Ok(i16::from_le_bytes([b[0], b[1]]) as i64)
    }

    pub fn read_ui32(&mut self) -> Res<i64> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64)
    }

    pub fn read_string(&mut self) -> Res<String> {
        self.align();
        let rest = self.data.get(self.pos..).unwrap_or(&[]);
        let len = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or("unterminated SWF string")?;
        let s = String::from_utf8_lossy(&rest[..len]).into_owned();
        self.pos += len + 1;
        Ok(s)
    }

    pub fn tell(&self) -> usize {
        self.pos
    }
}

#[derive(Default)]
pub struct BitWriter {
    data: Vec<u8>,
    current: u32,
    bit_pos: u32,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn write_ubits(&mut self, n: u32, value: i64) {
        for i in (0..n).rev() {
            let bit = ((value >> i) & 1) as u32;
            self.current = (self.current << 1) | bit;
            self.bit_pos += 1;
            if self.bit_pos == 8 {
                self.data.push(self.current as u8);
                self.current = 0;
                self.bit_pos = 0;
            }
        }
    }

    pub fn write_sbits(&mut self, n: u32, value: i64) {
        let value = if value < 0 { value + (1 << n) } else { value };
        self.write_ubits(n, value);
    }

    pub fn write_fbits(&mut self, n: u32, value: f64) {
        self.write_sbits(n, (value * 65536.0) as i64);
    }

    pub fn align(&mut self) {
        if self.bit_pos != 0 {
            self.current <<= 8 - self.bit_pos;
            self.data.push(self.current as u8);
            self.current = 0;
            self.bit_pos = 0;
        }
    }

    pub fn write_ui8(&mut self, v: i64) {
        self.align();
        self.data.push(v as u8);
    }

    pub fn write_ui16(&mut self, v: i64) {
        self.align();
        self.data.extend_from_slice(&(v as u16).to_le_bytes());
    }

    pub fn write_si16(&mut self, v: i64) {
        self.align();
        self.data.extend_from_slice(&(v as i16).to_le_bytes());
    }

    pub fn write_ui32(&mut self, v: i64) {
        self.align();
        self.data.extend_from_slice(&(v as u32).to_le_bytes());
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) {
        self.align();
        self.data.extend_from_slice(bytes);
    }

    pub fn write_string(&mut self, s: &str) {
        self.align();
        self.data.extend_from_slice(s.as_bytes());
        self.data.push(0);
    }

    pub fn into_bytes(mut self) -> Vec<u8> {
        self.align();
        self.data
    }
}

/// Minimum bits for a signed value. `-1` takes 2, which keeps output bytes identical to the original encoder.
pub fn sbits_needed(value: i64) -> u32 {
    match value {
        0 => 0,
        v if v > 0 => 64 - v.leading_zeros() + 1,
        -1 => 2,
        v => 64 - (-(v + 1)).leading_zeros() + 1,
    }
}

pub fn ubits_needed(value: i64) -> u32 {
    if value <= 0 { 0 } else { 64 - value.leading_zeros() }
}

fn fbits_needed(value: f64) -> u32 {
    sbits_needed((value * 65536.0) as i64)
}

fn max_sbits(values: &[i64]) -> u32 {
    if values.iter().any(|&v| v != 0) {
        values.iter().map(|&v| sbits_needed(v)).max().unwrap_or(0)
    } else {
        0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub xmin: i64,
    pub xmax: i64,
    pub ymin: i64,
    pub ymax: i64,
}

impl Rect {
    pub fn parse(r: &mut BitReader) -> Res<Self> {
        let n = r.read_ubits(5)? as u32;
        Ok(Self {
            xmin: r.read_sbits(n)?,
            xmax: r.read_sbits(n)?,
            ymin: r.read_sbits(n)?,
            ymax: r.read_sbits(n)?,
        })
    }

    pub fn write(&self, w: &mut BitWriter) {
        let vals = [self.xmin, self.xmax, self.ymin, self.ymax];
        let n = max_sbits(&vals);
        w.write_ubits(5, n as i64);
        for v in vals {
            w.write_sbits(n, v);
        }
    }

    pub fn width_px(&self) -> i64 {
        (self.xmax - self.xmin).div_euclid(TWIPS_PER_PIXEL)
    }

    pub fn height_px(&self) -> i64 {
        (self.ymax - self.ymin).div_euclid(TWIPS_PER_PIXEL)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Matrix {
    pub scale_x: f64,
    pub scale_y: f64,
    pub rotate_skew_0: f64,
    pub rotate_skew_1: f64,
    pub translate_x: i64,
    pub translate_y: i64,
}

impl Default for Matrix {
    fn default() -> Self {
        Self {
            scale_x: 1.0,
            scale_y: 1.0,
            rotate_skew_0: 0.0,
            rotate_skew_1: 0.0,
            translate_x: 0,
            translate_y: 0,
        }
    }
}

impl Matrix {
    pub fn parse(r: &mut BitReader) -> Res<Self> {
        let mut m = Self::default();
        if r.read_ubits(1)? != 0 {
            let n = r.read_ubits(5)? as u32;
            m.scale_x = r.read_fbits(n)?;
            m.scale_y = r.read_fbits(n)?;
        }
        if r.read_ubits(1)? != 0 {
            let n = r.read_ubits(5)? as u32;
            m.rotate_skew_0 = r.read_fbits(n)?;
            m.rotate_skew_1 = r.read_fbits(n)?;
        }
        let n = r.read_ubits(5)? as u32;
        m.translate_x = r.read_sbits(n)?;
        m.translate_y = r.read_sbits(n)?;
        r.align();
        Ok(m)
    }

    pub fn write(&self, w: &mut BitWriter) {
        let has_scale = self.scale_x != 1.0 || self.scale_y != 1.0;
        w.write_ubits(1, has_scale as i64);
        if has_scale {
            let n = fbits_needed(self.scale_x).max(fbits_needed(self.scale_y));
            w.write_ubits(5, n as i64);
            w.write_fbits(n, self.scale_x);
            w.write_fbits(n, self.scale_y);
        }
        let has_rotate = self.rotate_skew_0 != 0.0 || self.rotate_skew_1 != 0.0;
        w.write_ubits(1, has_rotate as i64);
        if has_rotate {
            let n = fbits_needed(self.rotate_skew_0).max(fbits_needed(self.rotate_skew_1));
            w.write_ubits(5, n as i64);
            w.write_fbits(n, self.rotate_skew_0);
            w.write_fbits(n, self.rotate_skew_1);
        }
        let n = max_sbits(&[self.translate_x, self.translate_y]);
        w.write_ubits(5, n as i64);
        w.write_sbits(n, self.translate_x);
        w.write_sbits(n, self.translate_y);
        w.align();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Default for Rgba {
    fn default() -> Self {
        Self { r: 0, g: 0, b: 0, a: 255 }
    }
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub fn parse_rgb(r: &mut BitReader) -> Res<Self> {
        Ok(Self::new(
            r.read_ui8()? as u8,
            r.read_ui8()? as u8,
            r.read_ui8()? as u8,
            255,
        ))
    }

    pub fn parse(r: &mut BitReader) -> Res<Self> {
        Ok(Self::new(
            r.read_ui8()? as u8,
            r.read_ui8()? as u8,
            r.read_ui8()? as u8,
            r.read_ui8()? as u8,
        ))
    }

    pub fn write_rgb(&self, w: &mut BitWriter) {
        w.write_ui8(self.r as i64);
        w.write_ui8(self.g as i64);
        w.write_ui8(self.b as i64);
    }

    pub fn write(&self, w: &mut BitWriter) {
        self.write_rgb(w);
        w.write_ui8(self.a as i64);
    }

    pub fn to_hex(&self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    pub fn from_hex(h: &str, alpha: u8) -> Res<Self> {
        let h = h.trim_start_matches('#');
        let part = |i: usize| -> Res<u8> {
            h.get(i..i + 2)
                .and_then(|s| u8::from_str_radix(s, 16).ok())
                .ok_or_else(|| format!("invalid hex color {h:?}"))
        };
        Ok(Self::new(part(0)?, part(2)?, part(4)?, alpha))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GradientRecord {
    pub ratio: u8,
    pub color: Rgba,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Gradient {
    pub spread: u8,
    pub interpolation: u8,
    pub records: Vec<GradientRecord>,
}

fn parse_color(r: &mut BitReader, has_alpha: bool) -> Res<Rgba> {
    if has_alpha { Rgba::parse(r) } else { Rgba::parse_rgb(r) }
}

fn write_color(w: &mut BitWriter, c: &Rgba, has_alpha: bool) {
    if has_alpha { c.write(w) } else { c.write_rgb(w) }
}

impl Gradient {
    pub fn parse(r: &mut BitReader, has_alpha: bool) -> Res<Self> {
        let spread = r.read_ubits(2)? as u8;
        let interpolation = r.read_ubits(2)? as u8;
        let count = r.read_ubits(4)?;
        let mut records = Vec::new();
        for _ in 0..count {
            let ratio = r.read_ui8()? as u8;
            records.push(GradientRecord {
                ratio,
                color: parse_color(r, has_alpha)?,
            });
        }
        Ok(Self { spread, interpolation, records })
    }

    pub fn write(&self, w: &mut BitWriter, has_alpha: bool) {
        w.write_ubits(2, self.spread as i64);
        w.write_ubits(2, self.interpolation as i64);
        w.write_ubits(4, self.records.len() as i64);
        for rec in &self.records {
            w.write_ui8(rec.ratio as i64);
            write_color(w, &rec.color, has_alpha);
        }
    }
}

/// 0x00 solid, 0x10 linear gradient, 0x12 radial gradient, 0x13 focal radial,
/// 0x40-0x43 bitmap.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FillStyle {
    pub fill_type: u8,
    pub color: Option<Rgba>,
    pub gradient_matrix: Option<Matrix>,
    pub gradient: Option<Gradient>,
    pub bitmap_id: Option<u16>,
    pub bitmap_matrix: Option<Matrix>,
    pub focal_point: f64,
}

impl FillStyle {
    pub fn solid(color: Rgba) -> Self {
        Self {
            color: Some(color),
            ..Self::default()
        }
    }

    pub fn parse(r: &mut BitReader, has_alpha: bool) -> Res<Self> {
        let ft = r.read_ui8()? as u8;
        let mut s = Self { fill_type: ft, ..Self::default() };
        match ft {
            0x00 => s.color = Some(parse_color(r, has_alpha)?),
            0x10 | 0x12 | 0x13 => {
                s.gradient_matrix = Some(Matrix::parse(r)?);
                s.gradient = Some(Gradient::parse(r, has_alpha)?);
                if ft == 0x13 {
                    s.focal_point = r.read_si16()? as f64 / 256.0;
                }
            }
            0x40..=0x43 => {
                s.bitmap_id = Some(r.read_ui16()? as u16);
                s.bitmap_matrix = Some(Matrix::parse(r)?);
            }
            _ => {}
        }
        Ok(s)
    }

    pub fn write(&self, w: &mut BitWriter, has_alpha: bool) -> Res<()> {
        w.write_ui8(self.fill_type as i64);
        match self.fill_type {
            0x00 => write_color(w, self.color.as_ref().ok_or("solid fill has no color")?, has_alpha),
            0x10 | 0x12 | 0x13 => {
                self.gradient_matrix.ok_or("gradient fill has no matrix")?.write(w);
                self.gradient
                    .as_ref()
                    .ok_or("gradient fill has no gradient")?
                    .write(w, has_alpha);
                if self.fill_type == 0x13 {
                    w.write_si16((self.focal_point * 256.0).round_ties_even() as i64);
                }
            }
            0x40..=0x43 => {
                w.write_ui16(self.bitmap_id.ok_or("bitmap fill has no id")? as i64);
                self.bitmap_matrix.ok_or("bitmap fill has no matrix")?.write(w);
            }
            _ => {}
        }
        Ok(())
    }
}

/// SWF <=3 line style: width + color.
#[derive(Debug, Clone, PartialEq)]
pub struct LineStyle {
    pub width: i64,
    pub color: Rgba,
}

impl LineStyle {
    pub fn parse(r: &mut BitReader, has_alpha: bool) -> Res<Self> {
        let width = r.read_ui16()?;
        Ok(Self { width, color: parse_color(r, has_alpha)? })
    }

    pub fn write(&self, w: &mut BitWriter, has_alpha: bool) {
        w.write_ui16(self.width);
        write_color(w, &self.color, has_alpha);
    }
}

/// SWF 4+ line style with caps and joins.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LineStyle2 {
    pub width: i64,
    pub start_cap: u8,
    pub join_style: u8,
    pub no_hscale: bool,
    pub no_vscale: bool,
    pub pixel_hinting: bool,
    pub no_close: bool,
    pub end_cap: u8,
    pub miter_limit: f64,
    pub color: Option<Rgba>,
    pub fill_style: Option<FillStyle>,
}

impl LineStyle2 {
    pub fn parse(r: &mut BitReader) -> Res<Self> {
        let width = r.read_ui16()?;
        let start_cap = r.read_ubits(2)? as u8;
        let join_style = r.read_ubits(2)? as u8;
        let has_fill = r.read_ubits(1)? != 0;
        let no_hscale = r.read_ubits(1)? != 0;
        let no_vscale = r.read_ubits(1)? != 0;
        let pixel_hinting = r.read_ubits(1)? != 0;
        r.read_ubits(5)?;
        let no_close = r.read_ubits(1)? != 0;
        let end_cap = r.read_ubits(2)? as u8;
        let miter_limit = if join_style == 2 { r.read_ui16()? as f64 / 256.0 } else { 0.0 };
        let (color, fill_style) = if has_fill {
            (None, Some(FillStyle::parse(r, true)?))
        } else {
            (Some(Rgba::parse(r)?), None)
        };
        Ok(Self {
            width,
            start_cap,
            join_style,
            no_hscale,
            no_vscale,
            pixel_hinting,
            no_close,
            end_cap,
            miter_limit,
            color,
            fill_style,
        })
    }

    pub fn write(&self, w: &mut BitWriter) -> Res<()> {
        w.write_ui16(self.width);
        w.write_ubits(2, self.start_cap as i64);
        w.write_ubits(2, self.join_style as i64);
        w.write_ubits(1, self.fill_style.is_some() as i64);
        w.write_ubits(1, self.no_hscale as i64);
        w.write_ubits(1, self.no_vscale as i64);
        w.write_ubits(1, self.pixel_hinting as i64);
        w.write_ubits(5, 0);
        w.write_ubits(1, self.no_close as i64);
        w.write_ubits(2, self.end_cap as i64);
        if self.join_style == 2 {
            w.write_ui16((self.miter_limit * 256.0) as i64);
        }
        match (&self.fill_style, &self.color) {
            (Some(f), _) => f.write(w, true)?,
            (None, Some(c)) => c.write(w),
            (None, None) => return Err("line style has neither fill nor color".into()),
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AnyLineStyle {
    Basic(LineStyle),
    Extended(LineStyle2),
}

fn read_style_count(r: &mut BitReader) -> Res<i64> {
    let count = r.read_ui8()?;
    if count == 0xFF { r.read_ui16() } else { Ok(count) }
}

fn write_style_count(w: &mut BitWriter, len: usize) {
    if len < 0xFF {
        w.write_ui8(len as i64);
    } else {
        w.write_ui8(0xFF);
        w.write_ui16(len as i64);
    }
}

pub fn parse_fill_styles(r: &mut BitReader, has_alpha: bool) -> Res<Vec<FillStyle>> {
    (0..read_style_count(r)?)
        .map(|_| FillStyle::parse(r, has_alpha))
        .collect()
}

pub fn parse_line_styles(
    r: &mut BitReader,
    shape_version: u8,
    has_alpha: bool,
) -> Res<Vec<AnyLineStyle>> {
    (0..read_style_count(r)?)
        .map(|_| {
            if shape_version >= 4 {
                LineStyle2::parse(r).map(AnyLineStyle::Extended)
            } else {
                LineStyle::parse(r, has_alpha).map(AnyLineStyle::Basic)
            }
        })
        .collect()
}

pub fn write_fill_styles(w: &mut BitWriter, styles: &[FillStyle], has_alpha: bool) -> Res<()> {
    write_style_count(w, styles.len());
    styles.iter().try_for_each(|s| s.write(w, has_alpha))
}

pub fn write_line_styles(
    w: &mut BitWriter,
    styles: &[AnyLineStyle],
    shape_version: u8,
    has_alpha: bool,
) -> Res<()> {
    write_style_count(w, styles.len());
    for s in styles {
        match s {
            AnyLineStyle::Extended(s) if shape_version >= 4 => s.write(w)?,
            AnyLineStyle::Extended(_) => {
                return Err("extended line style needs DefineShape4".into());
            }
            AnyLineStyle::Basic(s) => s.write(w, has_alpha),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_round_trip_and_size() {
        let rect = Rect { xmin: 0, xmax: 11000, ymin: 0, ymax: 8000 };
        let mut w = BitWriter::new();
        rect.write(&mut w);
        let bytes = w.into_bytes();
        let parsed = Rect::parse(&mut BitReader::new(&bytes)).unwrap();
        assert_eq!(parsed, rect);
        assert_eq!((parsed.width_px(), parsed.height_px()), (550, 400));
    }

    #[test]
    fn matrix_round_trip() {
        let m = Matrix { scale_x: 0.5, scale_y: 2.0, translate_x: -40, translate_y: 300, ..Matrix::default() };
        let mut w = BitWriter::new();
        m.write(&mut w);
        let bytes = w.into_bytes();
        assert_eq!(Matrix::parse(&mut BitReader::new(&bytes)).unwrap(), m);
    }
}
