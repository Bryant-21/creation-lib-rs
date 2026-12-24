//! Versioned vector-library geometry shared by indexing, preview and placement.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

use crate::project::merge_shapes;
use crate::shapes::{ShapeDef, ShapeRecord, StyleChange};
use crate::svg_io::{parse_svg, svg_to_shapes_skipping};
use crate::tags::{DefineShapeTag, SHAPE_TAG_FOR_VERSION};
use crate::types::{AnyLineStyle, FillStyle, Res, Rgba};

pub const MAX_ASSET_BYTES: usize = 16 * 1024 * 1024;
pub const FORMAT: &str = "swf-library-v2";

pub struct EncodedGeometry {
    pub tag_code: u16,
    pub tag_data: String,
}

impl EncodedGeometry {
    /// `{"format": ..., "tag_code": ..., "tag_data": ...}` in the library's key order.
    pub fn to_json(&self) -> String {
        format!(
            "{{\"format\": \"{FORMAT}\", \"tag_code\": {}, \"tag_data\": \"{}\"}}",
            self.tag_code, self.tag_data
        )
    }
}

pub fn encoded_geometry(shape: &ShapeDef) -> Res<EncodedGeometry> {
    let tag_code = *SHAPE_TAG_FOR_VERSION
        .get(shape.shape_version as usize)
        .filter(|&&c| c != 0)
        .ok_or("unsupported shape version")?;
    let bytes = DefineShapeTag { shape: shape.clone(), tag_id: tag_code }.to_bytes()?;
    Ok(EncodedGeometry { tag_code, tag_data: STANDARD.encode(bytes) })
}

fn json_i64(v: &Value, key: &str) -> Res<i64> {
    v.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("indexed record is missing integer '{key}'"))
}

/// Decode authoritative tags, or recover a legacy index entry (generated SVG
/// without its preview background, or raw fill/record lists). Returns the shape
/// and a warning for lossy recoveries.
pub fn decode_geometry(blob: &[u8], svg: &str) -> Res<(ShapeDef, String)> {
    if blob.len() > MAX_ASSET_BYTES || svg.len() > MAX_ASSET_BYTES {
        return Err("Library geometry exceeds the 16 MB asset limit".into());
    }
    let data: Value = if blob.is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_slice(blob).map_err(|e| format!("Library geometry is not valid JSON: {e}"))?
    };
    if !data.is_object() {
        return Err("Library geometry must contain an object".into());
    }

    let (shape, warning) = if data.get("format").and_then(Value::as_str) == Some(FORMAT) {
        let code = data
            .get("tag_code")
            .and_then(Value::as_u64)
            .and_then(|c| u16::try_from(c).ok())
            .ok_or("Library geometry is missing tag_code")?;
        if !SHAPE_TAG_FOR_VERSION[1..].contains(&code) {
            return Err("Library entry does not contain a vector definition".into());
        }
        let bytes = STANDARD
            .decode(data.get("tag_data").and_then(Value::as_str).ok_or("Library geometry is missing tag_data")?)
            .map_err(|e| format!("Library tag_data is not valid base64: {e}"))?;
        (DefineShapeTag::parse(&bytes, code)?.shape, String::new())
    } else if !svg.is_empty() {
        (
            recover_from_svg(svg)?,
            "Legacy SVG recovery: source gradients may be flattened. Rebuild the index for full geometry.".to_string(),
        )
    } else {
        (
            recover_from_records(&data)?,
            "Legacy geometry: alpha/strokes/gradients may be missing. Rebuild the index for full geometry.".to_string(),
        )
    };
    validate_geometry(&shape)?;
    Ok((shape, warning))
}

fn recover_from_svg(svg: &str) -> Res<ShapeDef> {
    let doc = parse_svg(svg)?;
    let root = doc.root_element();
    let mut background = None;
    if let Some(child) = root.children().find(|c| c.is_element()) {
        // Legacy index exports prepend this preview-only rect.
        if child.tag_name().name() == "rect" && child.attribute("fill") == Some("#333333") {
            let view = root
                .attribute("viewBox")
                .unwrap_or("")
                .split_whitespace()
                .map(|v| v.parse::<f64>().map_err(|_| format!("bad viewBox value {v:?}")))
                .collect::<Res<Vec<_>>>()?;
            let mut rect = Vec::new();
            for name in ["x", "y", "width", "height"] {
                let text = child.attribute(name).unwrap_or("0");
                rect.push(text.trim().parse::<f64>().map_err(|_| format!("bad rect {name} {text:?}"))?);
            }
            if view.len() == 4 && view.iter().zip(&rect).all(|(a, b)| (a - b).abs() < 0.011) {
                background = Some(child.id());
            }
        }
    }
    let skipped = |n: &roxmltree::Node| Some(n.id()) == background;
    let stroked = root.descendants().filter(|n| n.is_element() && !skipped(n)).any(|e| {
        // Descendants of the removed rect are gone with it.
        let under_background = e.ancestors().any(|a| skipped(&a));
        !under_background && e.attribute("stroke").is_some_and(|s| s != "none")
    });
    if stroked {
        return Err("Legacy index omitted stroke geometry; rebuild this library in Settings > Indexes".into());
    }
    let shapes = svg_to_shapes_skipping(&doc, background)?;
    if shapes.is_empty() {
        return Err("Library entry has no drawable vector paths".into());
    }
    Ok(merge_shapes(&shapes, 1))
}

fn recover_from_records(data: &Value) -> Res<ShapeDef> {
    let empty = Vec::new();
    let mut fills = Vec::new();
    for style in data.get("fill_styles").and_then(Value::as_array).unwrap_or(&empty) {
        if style.get("type").and_then(Value::as_i64).unwrap_or(0) != 0 {
            return Err("Legacy gradient data is incomplete; rebuild this library".into());
        }
        let color = style
            .get("color")
            .and_then(Value::as_str)
            .ok_or("indexed fill has no color")?
            .trim_start_matches('#');
        if color.len() != 6 && color.len() != 8 {
            return Err("Invalid indexed fill color".into());
        }
        let alpha = if color.len() == 8 {
            u8::from_str_radix(&color[6..8], 16).map_err(|_| "Invalid indexed fill color")?
        } else {
            255
        };
        fills.push(FillStyle::solid(Rgba::from_hex(color, alpha).map_err(|_| "Invalid indexed fill color")?));
    }

    let mut records = Vec::new();
    for rec in data.get("records").and_then(Value::as_array).unwrap_or(&empty) {
        let kind = rec.get("type").and_then(Value::as_str).ok_or("indexed record has no type")?;
        records.push(match kind {
            "sc" => {
                let moves = rec.get("move").and_then(Value::as_bool).unwrap_or(false)
                    || rec.get("move").and_then(Value::as_i64).is_some_and(|m| m != 0);
                let opt = |key: &str| rec.get(key).and_then(Value::as_i64);
                ShapeRecord::Style(StyleChange {
                    move_x: moves.then(|| opt("dx").unwrap_or(0)),
                    move_y: moves.then(|| opt("dy").unwrap_or(0)),
                    fill0: opt("fill0"),
                    fill1: opt("fill1"),
                    ..StyleChange::default()
                })
            }
            "se" => ShapeRecord::Straight { dx: json_i64(rec, "dx")?, dy: json_i64(rec, "dy")? },
            "ce" => ShapeRecord::Curved {
                cx: json_i64(rec, "cx")?,
                cy: json_i64(rec, "cy")?,
                ax: json_i64(rec, "ax")?,
                ay: json_i64(rec, "ay")?,
            },
            "end" => ShapeRecord::End,
            _ => return Err("Unrecognized indexed shape record".into()),
        });
    }

    let mut bounds = [0i64; 4];
    if let Some(list) = data.get("bounds").and_then(Value::as_array) {
        if list.len() == 4 {
            for (slot, v) in bounds.iter_mut().zip(list) {
                *slot = (v.as_f64().ok_or("indexed bounds must be numbers")? * 20.0).round_ties_even() as i64;
            }
        } else {
            return Err("Invalid vector bounds".into());
        }
    }
    Ok(ShapeDef {
        shape_id: 1,
        bounds,
        fill_styles: fills,
        line_styles: Vec::new(),
        records,
        shape_version: 3,
        edge_bounds: None,
        shape_flags: 0,
    })
}

pub fn validate_geometry(shape: &ShapeDef) -> Res<()> {
    let [x0, y0, x1, y1] = shape.bounds;
    if x1 <= x0 || y1 <= y0 {
        return Err("Vector has empty bounds".into());
    }
    if !matches!(shape.records.last(), Some(ShapeRecord::End)) {
        return Err("Vector has no complete shape records".into());
    }
    let drawable = shape.records.iter().any(|r| match r {
        ShapeRecord::Straight { dx, dy } => *dx != 0 || *dy != 0,
        ShapeRecord::Curved { cx, cy, ax, ay } => [*cx, *cy, *ax, *ay].iter().any(|&v| v != 0),
        _ => false,
    });
    if !drawable {
        return Err("Vector has no drawable edges".into());
    }

    let mut fills: Vec<&FillStyle> = shape.fill_styles.iter().collect();
    let mut lines: Vec<&AnyLineStyle> = shape.line_styles.iter().collect();
    for record in &shape.records {
        if let ShapeRecord::Style(sc) = record {
            fills.extend(sc.new_fill_styles.iter().flatten());
            lines.extend(sc.new_line_styles.iter().flatten());
        }
    }
    fills.extend(lines.iter().filter_map(|l| match l {
        AnyLineStyle::Extended(l) => l.fill_style.as_ref(),
        AnyLineStyle::Basic(_) => None,
    }));
    if fills.iter().any(|s| (0x40..=0x43).contains(&s.fill_type)) {
        return Err("Bitmap fill needs source movie assets; reuse its exported symbol in Document > Structure".into());
    }
    if fills.iter().any(|s| !matches!(s.fill_type, 0 | 0x10 | 0x12 | 0x13)) {
        return Err("Unsupported vector fill style".into());
    }
    if fills.is_empty() && lines.is_empty() {
        return Err("Vector has no fill or stroke styles".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svg_io::svg_to_shapes;

    fn rect_shape() -> ShapeDef {
        merge_shapes(
            &svg_to_shapes("<svg><rect x=\"0\" y=\"0\" width=\"10\" height=\"5\" fill=\"#ff0000\"/></svg>").unwrap(),
            1,
        )
    }

    #[test]
    fn authoritative_tags_round_trip() {
        let shape = rect_shape();
        let encoded = encoded_geometry(&shape).unwrap();
        let (decoded, warning) = decode_geometry(encoded.to_json().as_bytes(), "").unwrap();
        assert_eq!(decoded.bounds, shape.bounds);
        assert_eq!(decoded.records, shape.records);
        assert!(warning.is_empty());
    }

    #[test]
    fn validation_rejects_degenerate_shapes() {
        let mut shape = rect_shape();
        shape.bounds = [0, 0, 0, 0];
        assert!(validate_geometry(&shape).unwrap_err().contains("empty bounds"));
        let mut shape = rect_shape();
        shape.fill_styles[0].fill_type = 0x40;
        assert!(validate_geometry(&shape).unwrap_err().contains("Bitmap fill"));
        assert!(decode_geometry(b"[1]", "").unwrap_err().contains("must contain an object"));
    }
}
