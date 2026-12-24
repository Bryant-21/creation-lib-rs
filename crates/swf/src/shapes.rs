use crate::types::{
    AnyLineStyle, BitReader, BitWriter, FillStyle, Res, parse_fill_styles, parse_line_styles,
    sbits_needed, ubits_needed, write_fill_styles, write_line_styles,
};

#[derive(Debug, Clone, PartialEq)]
pub enum ShapeRecord {
    /// Straight segment, delta from the current position.
    Straight { dx: i64, dy: i64 },
    /// Quadratic bezier: `(cx, cy)` is the control point as a delta from the
    /// current position, `(ax, ay)` the anchor as a delta from the control point.
    Curved { cx: i64, cy: i64, ax: i64, ay: i64 },
    Style(StyleChange),
    End,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StyleChange {
    pub move_x: Option<i64>,
    pub move_y: Option<i64>,
    pub fill0: Option<i64>,
    pub fill1: Option<i64>,
    pub line: Option<i64>,
    pub new_fill_styles: Option<Vec<FillStyle>>,
    pub new_line_styles: Option<Vec<AnyLineStyle>>,
}

impl StyleChange {
    pub fn has_move(&self) -> bool {
        self.move_x.is_some()
    }

    pub fn has_new_styles(&self) -> bool {
        self.new_fill_styles.is_some()
    }
}

/// Bounds are `(xmin, ymin, xmax, ymax)` in twips.
#[derive(Debug, Clone, PartialEq)]
pub struct ShapeDef {
    pub shape_id: u16,
    pub bounds: [i64; 4],
    pub fill_styles: Vec<FillStyle>,
    pub line_styles: Vec<AnyLineStyle>,
    pub records: Vec<ShapeRecord>,
    pub shape_version: u8,
    pub edge_bounds: Option<[i64; 4]>,
    pub shape_flags: u8,
}

impl ShapeDef {
    pub fn bounds_px(&self) -> [f64; 4] {
        self.bounds.map(|v| v as f64 / 20.0)
    }
}

pub fn parse_shape_records(
    r: &mut BitReader,
    num_fill_bits: u32,
    num_line_bits: u32,
    shape_version: u8,
) -> Res<Vec<ShapeRecord>> {
    let (mut nfb, mut nlb) = (num_fill_bits, num_line_bits);
    let mut records = Vec::new();
    loop {
        if r.read_ubits(1)? != 0 {
            let straight = r.read_ubits(1)? != 0;
            let nbits = r.read_ubits(4)? as u32 + 2;
            if straight {
                let (dx, dy);
                if r.read_ubits(1)? != 0 {
                    dx = r.read_sbits(nbits)?;
                    dy = r.read_sbits(nbits)?;
                } else if r.read_ubits(1)? != 0 {
                    dx = 0;
                    dy = r.read_sbits(nbits)?;
                } else {
                    dx = r.read_sbits(nbits)?;
                    dy = 0;
                }
                records.push(ShapeRecord::Straight { dx, dy });
            } else {
                records.push(ShapeRecord::Curved {
                    cx: r.read_sbits(nbits)?,
                    cy: r.read_sbits(nbits)?,
                    ax: r.read_sbits(nbits)?,
                    ay: r.read_sbits(nbits)?,
                });
            }
        } else {
            let flags = r.read_ubits(5)?;
            if flags == 0 {
                records.push(ShapeRecord::End);
                return Ok(records);
            }
            let mut sc = StyleChange::default();
            if flags & 0x01 != 0 {
                let bits = r.read_ubits(5)? as u32;
                sc.move_x = Some(r.read_sbits(bits)?);
                sc.move_y = Some(r.read_sbits(bits)?);
            }
            if flags & 0x02 != 0 {
                sc.fill0 = Some(r.read_ubits(nfb)?);
            }
            if flags & 0x04 != 0 {
                sc.fill1 = Some(r.read_ubits(nfb)?);
            }
            if flags & 0x08 != 0 {
                sc.line = Some(r.read_ubits(nlb)?);
            }
            if flags & 0x10 != 0 {
                let has_alpha = shape_version >= 3;
                sc.new_fill_styles = Some(parse_fill_styles(r, has_alpha)?);
                sc.new_line_styles = Some(parse_line_styles(r, shape_version, has_alpha)?);
                nfb = r.read_ubits(4)? as u32;
                nlb = r.read_ubits(4)? as u32;
            }
            records.push(ShapeRecord::Style(sc));
        }
    }
}

pub fn write_shape_records(
    w: &mut BitWriter,
    records: &[ShapeRecord],
    num_fill_bits: u32,
    num_line_bits: u32,
    shape_version: u8,
) -> Res<()> {
    let (mut nfb, mut nlb) = (num_fill_bits, num_line_bits);
    for rec in records {
        match rec {
            ShapeRecord::Straight { dx, dy } => {
                w.write_ubits(1, 1);
                w.write_ubits(1, 1);
                let nbits = sbits_needed(*dx).max(sbits_needed(*dy)).max(2);
                w.write_ubits(4, nbits as i64 - 2);
                if *dx != 0 && *dy != 0 {
                    w.write_ubits(1, 1);
                    w.write_sbits(nbits, *dx);
                    w.write_sbits(nbits, *dy);
                } else if *dx == 0 {
                    w.write_ubits(1, 0);
                    w.write_ubits(1, 1);
                    w.write_sbits(nbits, *dy);
                } else {
                    w.write_ubits(1, 0);
                    w.write_ubits(1, 0);
                    w.write_sbits(nbits, *dx);
                }
            }
            ShapeRecord::Curved { cx, cy, ax, ay } => {
                w.write_ubits(1, 1);
                w.write_ubits(1, 0);
                let nbits = [*cx, *cy, *ax, *ay]
                    .iter()
                    .map(|&v| sbits_needed(v))
                    .max()
                    .unwrap_or(0)
                    .max(2);
                w.write_ubits(4, nbits as i64 - 2);
                for v in [*cx, *cy, *ax, *ay] {
                    w.write_sbits(nbits, v);
                }
            }
            ShapeRecord::Style(sc) => {
                w.write_ubits(1, 0);
                let mut flags = 0;
                for (set, bit) in [
                    (sc.has_move(), 0x01),
                    (sc.fill0.is_some(), 0x02),
                    (sc.fill1.is_some(), 0x04),
                    (sc.line.is_some(), 0x08),
                    (sc.has_new_styles(), 0x10),
                ] {
                    if set {
                        flags |= bit;
                    }
                }
                w.write_ubits(5, flags);
                if let Some(mx) = sc.move_x {
                    let my = sc.move_y.unwrap_or(0);
                    let bits = if mx != 0 || my != 0 {
                        sbits_needed(mx).max(sbits_needed(my))
                    } else {
                        0
                    };
                    w.write_ubits(5, bits as i64);
                    w.write_sbits(bits, mx);
                    w.write_sbits(bits, my);
                }
                if let Some(v) = sc.fill0 {
                    w.write_ubits(nfb, v);
                }
                if let Some(v) = sc.fill1 {
                    w.write_ubits(nfb, v);
                }
                if let Some(v) = sc.line {
                    w.write_ubits(nlb, v);
                }
                if let Some(fills) = &sc.new_fill_styles {
                    let lines = sc.new_line_styles.as_deref().unwrap_or(&[]);
                    let has_alpha = shape_version >= 3;
                    write_fill_styles(w, fills, has_alpha)?;
                    write_line_styles(w, lines, shape_version, has_alpha)?;
                    nfb = ubits_needed(fills.len() as i64);
                    nlb = ubits_needed(lines.len() as i64);
                    w.write_ubits(4, nfb as i64);
                    w.write_ubits(4, nlb as i64);
                }
            }
            ShapeRecord::End => {
                w.write_ubits(1, 0);
                w.write_ubits(5, 0);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_records_round_trip() {
        let records = vec![
            ShapeRecord::Style(StyleChange {
                move_x: Some(0),
                move_y: Some(0),
                fill1: Some(1),
                ..StyleChange::default()
            }),
            ShapeRecord::Straight { dx: 1000, dy: 0 },
            ShapeRecord::Straight { dx: 0, dy: 1000 },
            ShapeRecord::Straight { dx: -1000, dy: 0 },
            ShapeRecord::Straight { dx: 0, dy: -1000 },
            ShapeRecord::Curved { cx: 60, cy: -3, ax: 60, ay: 60 },
            ShapeRecord::Straight { dx: -5, dy: 7 },
            ShapeRecord::End,
        ];
        let mut w = BitWriter::new();
        write_shape_records(&mut w, &records, 1, 0, 1).unwrap();
        let bytes = w.into_bytes();
        let parsed = parse_shape_records(&mut BitReader::new(&bytes), 1, 0, 1).unwrap();
        assert_eq!(parsed, records);
    }
}
