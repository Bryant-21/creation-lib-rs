//! SVG to SWF shape conversion. Export emits one nonzero-winding path per style; import turns path, rect,
//! circle and ellipse into shape records and subdivides cubic curves into quadratics.

use std::collections::HashMap;

use crate::shapes::{ShapeDef, ShapeRecord, StyleChange};
use crate::types::{AnyLineStyle, FillStyle, Res, Rgba, TWIPS_PER_PIXEL};

pub const DEFAULT_SCALE: f64 = 1.0 / TWIPS_PER_PIXEL as f64;
pub const DEFAULT_BACKGROUND: &str = "#333333";

/// One shape edge in absolute twips; `control` is the quadratic control point.
#[derive(Clone, Copy, Debug)]
pub struct Segment {
    pub sx: i64,
    pub sy: i64,
    pub ex: i64,
    pub ey: i64,
    pub control: Option<(i64, i64)>,
}

/// Convert a shape to an SVG string.
///
/// SWF shapes are an unordered soup of edges tagged with the fill on their left (fillStyle0) and right
/// (fillStyle1). Edges are bucketed per fill style (fill0 reversed so a style's edges run one way), each
/// bucket is stitched into closed contours, and one nonzero-winding path is emitted per style: concentric
/// same-side contours accumulate and an oppositely wound cutout cancels to a hole. `scale` converts twips to
/// output units; `background` is the preview rect color, or `None` to omit it.
pub fn shape_to_svg(shape: &ShapeDef, scale: f64, background: Option<&str>) -> String {
    let [bx, by, bw, bh] = shape.bounds;
    let vw = (bw - bx) as f64 * scale;
    let vh = (bh - by) as f64 * scale;
    let (fill_buckets, line_buckets) = bucket_edges(shape);

    let mut paths: Vec<String> = Vec::new();
    for (style, segs) in &fill_buckets {
        let d = contours_d(segs, scale, true);
        let Some(color) = fill_color(style) else { continue };
        if d.is_empty() {
            continue;
        }
        let mut attrs = vec![format!("d=\"{d}\""), format!("fill=\"{}\"", color.to_hex())];
        if color.a < 255 {
            attrs.push(format!("fill-opacity=\"{:.2}\"", color.a as f64 / 255.0));
        }
        attrs.push("fill-rule=\"nonzero\"".to_string());
        paths.push(format!("<path {}/>", attrs.join(" ")));
    }
    for (style, segs) in &line_buckets {
        let d = contours_d(segs, scale, false);
        if d.is_empty() {
            continue;
        }
        let (width, color) = match style {
            AnyLineStyle::Basic(l) => (l.width, Some(l.color)),
            AnyLineStyle::Extended(l) => (
                l.width,
                l.color.or_else(|| l.fill_style.as_ref().and_then(fill_color)),
            ),
        };
        let Some(color) = color else { continue };
        let attrs = [
            format!("d=\"{d}\""),
            "fill=\"none\"".to_string(),
            format!("stroke=\"{}\"", color.to_hex()),
            format!("stroke-width=\"{:.2}\"", width as f64 * scale),
        ];
        paths.push(format!("<path {}/>", attrs.join(" ")));
    }

    let bg = match background.filter(|b| !b.is_empty()) {
        Some(color) => format!(
            "  <rect x=\"{:.2}\" y=\"{:.2}\" width=\"{vw:.2}\" height=\"{vh:.2}\" fill=\"{color}\"/>\n",
            bx as f64 * scale,
            by as f64 * scale
        ),
        None => String::new(),
    };
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{:.2} {:.2} {vw:.2} {vh:.2}\">\n{bg}  {}\n</svg>",
        bx as f64 * scale,
        by as f64 * scale,
        paths.join("\n  ")
    )
}

/// Buckets keep first-use order. A style table swap (new styles record) starts
/// fresh identities, so equal-looking styles from different tables stay apart.
pub type Buckets<S> = Vec<(S, Vec<Segment>)>;

pub fn bucket_edges(shape: &ShapeDef) -> (Buckets<&FillStyle>, Buckets<&AnyLineStyle>) {
    fn add<'a, S>(
        buckets: &mut Vec<(&'a S, Vec<Segment>)>,
        index: &mut HashMap<(usize, usize), usize>,
        key: (usize, usize),
        style: &'a S,
        seg: Segment,
    ) {
        let slot = *index.entry(key).or_insert_with(|| {
            buckets.push((style, Vec::new()));
            buckets.len() - 1
        });
        buckets[slot].1.push(seg);
    }

    let mut epoch = 0usize;
    let mut active_fills: Vec<&FillStyle> = shape.fill_styles.iter().collect();
    let mut active_lines: Vec<&AnyLineStyle> = shape.line_styles.iter().collect();
    let mut fill_buckets = Vec::new();
    let mut line_buckets = Vec::new();
    let mut fill_index = HashMap::new();
    let mut line_index = HashMap::new();
    let (mut f0, mut f1, mut ln) = (0i64, 0i64, 0i64);
    let (mut x, mut y) = (0i64, 0i64);

    for rec in &shape.records {
        let (sx, sy) = (x, y);
        let seg = match rec {
            ShapeRecord::Style(sc) => {
                if let Some(fills) = &sc.new_fill_styles {
                    epoch += 1;
                    active_fills = fills.iter().collect();
                    active_lines = sc.new_line_styles.iter().flatten().collect();
                    f0 = 0;
                    f1 = 0;
                    ln = 0;
                }
                if let Some(mx) = sc.move_x {
                    x = mx;
                    y = sc.move_y.unwrap_or(0);
                }
                f0 = sc.fill0.unwrap_or(f0);
                f1 = sc.fill1.unwrap_or(f1);
                ln = sc.line.unwrap_or(ln);
                continue;
            }
            ShapeRecord::Straight { dx, dy } => {
                x += dx;
                y += dy;
                Segment { sx, sy, ex: x, ey: y, control: None }
            }
            ShapeRecord::Curved { cx, cy, ax, ay } => {
                let control = (sx + cx, sy + cy);
                x = control.0 + ax;
                y = control.1 + ay;
                Segment { sx, sy, ex: x, ey: y, control: Some(control) }
            }
            ShapeRecord::End => continue,
        };
        let in_table = |i: i64, len: usize| i > 0 && i as usize <= len;
        if in_table(f1, active_fills.len()) {
            let i = f1 as usize - 1;
            add(&mut fill_buckets, &mut fill_index, (epoch, i), active_fills[i], seg);
        }
        if in_table(f0, active_fills.len()) {
            let i = f0 as usize - 1;
            let reversed = Segment { sx: seg.ex, sy: seg.ey, ex: seg.sx, ey: seg.sy, ..seg };
            add(&mut fill_buckets, &mut fill_index, (epoch, i), active_fills[i], reversed);
        }
        if in_table(ln, active_lines.len()) {
            let i = ln as usize - 1;
            add(&mut line_buckets, &mut line_index, (epoch, i), active_lines[i], seg);
        }
    }
    (fill_buckets, line_buckets)
}

/// Chain edges into contours by matching exact integer-twip endpoints.
pub fn stitch(segments: &[Segment]) -> Vec<Vec<Segment>> {
    let mut starts: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (i, s) in segments.iter().enumerate() {
        starts.entry((s.sx, s.sy)).or_default().push(i);
    }
    let mut used = vec![false; segments.len()];
    let mut loops = Vec::new();
    for i in 0..segments.len() {
        if used[i] {
            continue;
        }
        let mut contour = Vec::new();
        let mut cur = Some(i);
        while let Some(c) = cur {
            if used[c] {
                break;
            }
            used[c] = true;
            let s = segments[c];
            contour.push(s);
            cur = starts
                .get(&(s.ex, s.ey))
                .and_then(|list| list.iter().copied().find(|&j| !used[j]));
        }
        loops.push(contour);
    }
    loops
}

fn contours_d(segments: &[Segment], scale: f64, close: bool) -> String {
    let n = |v: i64| format!("{:.2}", v as f64 * scale);
    let mut parts = Vec::new();
    for contour in stitch(segments) {
        let (first, last) = (contour[0], contour[contour.len() - 1]);
        let mut d = vec![format!("M {} {}", n(first.sx), n(first.sy))];
        for s in &contour {
            d.push(match s.control {
                None => format!("L {} {}", n(s.ex), n(s.ey)),
                Some((cx, cy)) => format!("Q {} {} {} {}", n(cx), n(cy), n(s.ex), n(s.ey)),
            });
        }
        if close || (last.ex, last.ey) == (first.sx, first.sy) {
            d.push("Z".to_string());
        }
        parts.push(d.join(" "));
    }
    parts.join(" ")
}

/// Solid color, or a gradient's middle stop as a flat approximation; `None` for
/// bitmap fills.
pub fn fill_color(style: &FillStyle) -> Option<Rgba> {
    if let Some(c) = style.color {
        return Some(c);
    }
    let records = &style.gradient.as_ref()?.records;
    records.get(records.len() / 2).map(|r| r.color)
}

fn local_name(tag: &roxmltree::Node) -> String {
    tag.tag_name().name().to_string()
}

fn py_float(s: &str) -> Res<f64> {
    s.trim()
        .parse::<f64>()
        .map_err(|_| format!("could not convert string to float: {s:?}"))
}

fn attr_f64(elem: &roxmltree::Node, name: &str, default: f64) -> Res<f64> {
    elem.attribute(name).map_or(Ok(default), py_float)
}

fn drawable<'a, 'b>(
    parent: roxmltree::Node<'a, 'b>,
    skip: Option<roxmltree::NodeId>,
    out: &mut Vec<roxmltree::Node<'a, 'b>>,
) {
    for child in parent.children().filter(|c| c.is_element() && Some(c.id()) != skip) {
        match local_name(&child).as_str() {
            "g" => drawable(child, skip, out),
            "path" | "rect" | "circle" | "ellipse" | "line" | "polygon" => out.push(child),
            _ => {}
        }
    }
}

fn parse_fill(fill: &str) -> Res<Rgba> {
    Ok(match fill {
        "" | "none" => Rgba::new(0, 0, 0, 0),
        "white" => Rgba::new(255, 255, 255, 255),
        "black" => Rgba::new(0, 0, 0, 255),
        f if f.starts_with('#') => Rgba::from_hex(f, 255)?,
        _ => Rgba::new(255, 255, 255, 255),
    })
}

/// Parse SVG content into shapes. Handles path, rect, circle, ellipse; groups
/// are flattened and other elements are skipped.
pub fn svg_to_shapes(svg: &str) -> Res<Vec<ShapeDef>> {
    svg_to_shapes_skipping(&parse_svg(svg)?, None)
}

pub(crate) fn parse_svg(svg: &str) -> Res<roxmltree::Document<'_>> {
    roxmltree::Document::parse_with_options(
        svg,
        roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() },
    )
    .map_err(|e| format!("invalid SVG: {e}"))
}

/// [`svg_to_shapes`] over a parsed document, ignoring the subtree rooted at `skip`.
pub(crate) fn svg_to_shapes_skipping(
    doc: &roxmltree::Document,
    skip: Option<roxmltree::NodeId>,
) -> Res<Vec<ShapeDef>> {
    let mut elements = Vec::new();
    drawable(doc.root_element(), skip, &mut elements);

    let mut shapes = Vec::new();
    for elem in elements {
        let mut color = parse_fill(elem.attribute("fill").unwrap_or("white"))?;
        let opacity = attr_f64(&elem, "fill-opacity", 1.0)? * attr_f64(&elem, "opacity", 1.0)?;
        color.a = (color.a as f64 * opacity.clamp(0.0, 1.0)).round_ties_even() as u8;

        let mut records = match local_name(&elem).as_str() {
            "path" => parse_path_d(elem.attribute("d").unwrap_or(""))?,
            "rect" => rect_records(&elem)?,
            "circle" => {
                let r = attr_f64(&elem, "r", 0.0)?;
                ellipse_records(attr_f64(&elem, "cx", 0.0)?, attr_f64(&elem, "cy", 0.0)?, r, r)
            }
            "ellipse" => ellipse_records(
                attr_f64(&elem, "cx", 0.0)?,
                attr_f64(&elem, "cy", 0.0)?,
                attr_f64(&elem, "rx", 0.0)?,
                attr_f64(&elem, "ry", 0.0)?,
            ),
            _ => continue,
        };
        if records.is_empty() {
            continue;
        }
        records.insert(0, ShapeRecord::Style(StyleChange { fill1: Some(1), ..Default::default() }));
        records.push(ShapeRecord::End);
        shapes.push(ShapeDef {
            shape_id: shapes.len() as u16 + 1,
            bounds: compute_bounds(&records),
            fill_styles: vec![FillStyle::solid(color)],
            line_styles: Vec::new(),
            records,
            shape_version: 3,
            edge_bounds: None,
            shape_flags: 0,
        });
    }
    Ok(shapes)
}

fn tokenize_path(d: &str) -> Vec<&str> {
    let b = d.as_bytes();
    let digits = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_alphabetic() {
            tokens.push(&d[i..=i]);
            i += 1;
            continue;
        }
        let mut j = i;
        if matches!(b[j], b'-' | b'+') {
            j += 1;
        }
        let mut k = j;
        while digits(k) {
            k += 1;
        }
        let end = if b.get(k) == Some(&b'.') && digits(k + 1) {
            k += 1;
            while digits(k) {
                k += 1;
            }
            Some(k)
        } else if k > j {
            Some(if b.get(k) == Some(&b'.') { k + 1 } else { k })
        } else {
            None
        };
        let Some(mut end) = end else {
            i += 1;
            continue;
        };
        if matches!(b.get(end), Some(b'e' | b'E')) {
            let mut m = end + 1;
            if matches!(b.get(m), Some(b'-' | b'+')) {
                m += 1;
            }
            if digits(m) {
                while digits(m) {
                    m += 1;
                }
                end = m;
            }
        }
        tokens.push(&d[i..end]);
        i = end;
    }
    tokens
}

fn twips(v: f64) -> i64 {
    (v * TWIPS_PER_PIXEL as f64).round_ties_even() as i64
}

fn parse_path_d(d: &str) -> Res<Vec<ShapeRecord>> {
    let tokens = tokenize_path(d);
    let mut records = Vec::new();
    let mut i = 0;
    let (mut cx, mut cy) = (0.0f64, 0.0f64);
    let (mut start_x, mut start_y) = (0.0f64, 0.0f64);
    let mut current = "L";

    let next = |i: &mut usize| -> Res<f64> {
        let token = tokens.get(*i).ok_or("SVG path ended mid-command")?;
        *i += 1;
        py_float(token)
    };
    let straight = |dx: i64, dy: i64| ShapeRecord::Straight { dx, dy };
    let moveto = |x: f64, y: f64| {
        ShapeRecord::Style(StyleChange {
            move_x: Some(twips(x)),
            move_y: Some(twips(y)),
            ..Default::default()
        })
    };

    while i < tokens.len() {
        let mut cmd = tokens[i];
        if cmd.as_bytes()[0].is_ascii_alphabetic() {
            i += 1;
            current = cmd;
        } else {
            cmd = current;
        }
        match cmd {
            "M" => {
                let (x, y) = (next(&mut i)?, next(&mut i)?);
                records.push(moveto(x, y));
                (cx, cy, start_x, start_y) = (x, y, x, y);
                current = "L";
            }
            "m" => {
                cx += next(&mut i)?;
                cy += next(&mut i)?;
                records.push(moveto(cx, cy));
                (start_x, start_y) = (cx, cy);
                current = "l";
            }
            "L" => {
                let (x, y) = (next(&mut i)?, next(&mut i)?);
                records.push(straight(twips(x) - twips(cx), twips(y) - twips(cy)));
                (cx, cy) = (x, y);
            }
            "l" => {
                let (dx, dy) = (next(&mut i)?, next(&mut i)?);
                records.push(straight(twips(cx + dx) - twips(cx), twips(cy + dy) - twips(cy)));
                cx += dx;
                cy += dy;
            }
            "H" => {
                let x = next(&mut i)?;
                records.push(straight(twips(x) - twips(cx), 0));
                cx = x;
            }
            "h" => {
                let dx = next(&mut i)?;
                records.push(straight(twips(cx + dx) - twips(cx), 0));
                cx += dx;
            }
            "V" => {
                let y = next(&mut i)?;
                records.push(straight(0, twips(y) - twips(cy)));
                cy = y;
            }
            "v" => {
                let dy = next(&mut i)?;
                records.push(straight(0, twips(cy + dy) - twips(cy)));
                cy += dy;
            }
            "C" | "c" => {
                let mut p = [0.0f64; 6];
                for v in &mut p {
                    *v = next(&mut i)?;
                }
                let (dx, dy) = if cmd == "c" { (cx, cy) } else { (0.0, 0.0) };
                records.extend(cubic_to_quadratics(
                    (cx, cy),
                    (dx + p[0], dy + p[1]),
                    (dx + p[2], dy + p[3]),
                    (dx + p[4], dy + p[5]),
                    0.5,
                    0,
                )?);
                (cx, cy) = (dx + p[4], dy + p[5]);
            }
            "Q" => {
                let (qx, qy) = (next(&mut i)?, next(&mut i)?);
                let (ex, ey) = (next(&mut i)?, next(&mut i)?);
                records.push(ShapeRecord::Curved {
                    cx: twips(qx) - twips(cx),
                    cy: twips(qy) - twips(cy),
                    ax: twips(ex) - twips(qx),
                    ay: twips(ey) - twips(qy),
                });
                (cx, cy) = (ex, ey);
            }
            "q" => {
                let (dcx, dcy) = (next(&mut i)?, next(&mut i)?);
                let (dx, dy) = (next(&mut i)?, next(&mut i)?);
                records.push(ShapeRecord::Curved {
                    cx: twips(cx + dcx) - twips(cx),
                    cy: twips(cy + dcy) - twips(cy),
                    ax: twips(cx + dx) - twips(cx + dcx),
                    ay: twips(cy + dy) - twips(cy + dcy),
                });
                cx += dx;
                cy += dy;
            }
            "Z" | "z" => {
                let (dx, dy) = (twips(start_x) - twips(cx), twips(start_y) - twips(cy));
                if dx != 0 || dy != 0 {
                    records.push(straight(dx, dy));
                }
                (cx, cy) = (start_x, start_y);
                current = "";
            }
            other => {
                return Err(format!(
                    "Unsupported SVG path command {other}; convert arcs/smooth curves to explicit curves before importing"
                ));
            }
        }
    }
    Ok(records)
}

type Point = (f64, f64);

/// Approximate a cubic with quadratics, subdividing at t=0.5 until the worst
/// sampled error is within `tolerance` pixels.
fn cubic_to_quadratics(
    p0: Point,
    c1: Point,
    c2: Point,
    p3: Point,
    tolerance: f64,
    depth: u32,
) -> Res<Vec<ShapeRecord>> {
    let q = (
        (3.0 * (c1.0 + c2.0) - (p0.0 + p3.0)) / 4.0,
        (3.0 * (c1.1 + c2.1) - (p0.1 + p3.1)) / 4.0,
    );
    let error = [0.25f64, 0.5, 0.75]
        .iter()
        .map(|&t| {
            let u = 1.0 - t;
            let bx = u.powi(3) * p0.0 + 3.0 * u * u * t * c1.0 + 3.0 * u * t * t * c2.0 + t.powi(3) * p3.0;
            let by = u.powi(3) * p0.1 + 3.0 * u * u * t * c1.1 + 3.0 * u * t * t * c2.1 + t.powi(3) * p3.1;
            let px = u * u * p0.0 + 2.0 * u * t * q.0 + t * t * p3.0;
            let py = u * u * p0.1 + 2.0 * u * t * q.1 + t * t * p3.1;
            ((bx - px).powi(2) + (by - py).powi(2)).sqrt()
        })
        .fold(0.0, f64::max);

    if error <= tolerance {
        return Ok(vec![ShapeRecord::Curved {
            cx: twips(q.0) - twips(p0.0),
            cy: twips(q.1) - twips(p0.1),
            ax: twips(p3.0) - twips(q.0),
            ay: twips(p3.1) - twips(q.1),
        }]);
    }
    if depth >= 16 {
        return Err("SVG curve exceeds the subdivision limit".into());
    }
    let mid = |a: Point, b: Point| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let (m01, m12, m23) = (mid(p0, c1), mid(c1, c2), mid(c2, p3));
    let (m012, m123) = (mid(m01, m12), mid(m12, m23));
    let m = mid(m012, m123);
    let mut out = cubic_to_quadratics(p0, m01, m012, m, tolerance, depth + 1)?;
    out.extend(cubic_to_quadratics(m, m123, m23, p3, tolerance, depth + 1)?);
    Ok(out)
}

fn rect_records(elem: &roxmltree::Node) -> Res<Vec<ShapeRecord>> {
    let tw = TWIPS_PER_PIXEL as f64;
    let (x, y) = (attr_f64(elem, "x", 0.0)?, attr_f64(elem, "y", 0.0)?);
    let (w, h) = (attr_f64(elem, "width", 0.0)?, attr_f64(elem, "height", 0.0)?);
    let straight = |dx: f64, dy: f64| ShapeRecord::Straight { dx: (dx * tw) as i64, dy: (dy * tw) as i64 };
    Ok(vec![
        ShapeRecord::Style(StyleChange {
            move_x: Some((x * tw) as i64),
            move_y: Some((y * tw) as i64),
            ..Default::default()
        }),
        straight(w, 0.0),
        straight(0.0, h),
        straight(-w, 0.0),
        straight(0.0, -h),
    ])
}

/// Four quadratic segments, starting at the right and running clockwise.
fn ellipse_records(cx: f64, cy: f64, rx: f64, ry: f64) -> Vec<ShapeRecord> {
    const KAPPA: f64 = 0.4142;
    let mut records = vec![ShapeRecord::Style(StyleChange {
        move_x: Some(twips(cx + rx)),
        move_y: Some(twips(cy)),
        ..Default::default()
    })];
    let quadrants = [
        ((cx + rx, cy + ry * KAPPA), (cx, cy + ry)),
        ((cx - rx * KAPPA, cy + ry), (cx - rx, cy)),
        ((cx - rx, cy - ry * KAPPA), (cx, cy - ry)),
        ((cx + rx * KAPPA, cy - ry), (cx + rx, cy)),
    ];
    let mut prev = (cx + rx, cy);
    for (ctrl, end) in quadrants {
        records.push(ShapeRecord::Curved {
            cx: twips(ctrl.0) - twips(prev.0),
            cy: twips(ctrl.1) - twips(prev.1),
            ax: twips(end.0) - twips(ctrl.0),
            ay: twips(end.1) - twips(ctrl.1),
        });
        prev = end;
    }
    records
}

/// Approximate bounding box over move targets, anchors and control points.
pub fn compute_bounds(records: &[ShapeRecord]) -> [i64; 4] {
    let (mut xs, mut ys) = (Vec::new(), Vec::new());
    let (mut cx, mut cy) = (0i64, 0i64);
    for rec in records {
        match rec {
            ShapeRecord::Style(sc) if sc.has_move() => {
                cx = sc.move_x.unwrap_or(0);
                cy = sc.move_y.unwrap_or(0);
                xs.push(cx);
                ys.push(cy);
            }
            ShapeRecord::Straight { dx, dy } => {
                cx += dx;
                cy += dy;
                xs.push(cx);
                ys.push(cy);
            }
            ShapeRecord::Curved { cx: qx, cy: qy, ax, ay } => {
                xs.push(cx + qx);
                ys.push(cy + qy);
                cx += qx + ax;
                cy += qy + ay;
                xs.push(cx);
                ys.push(cy);
            }
            _ => {}
        }
    }
    match (xs.iter().min(), ys.iter().min(), xs.iter().max(), ys.iter().max()) {
        (Some(&x0), Some(&y0), Some(&x1), Some(&y1)) => [x0, y0, x1, y1],
        _ => [0; 4],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square_shape() -> ShapeDef {
        let straight = |dx, dy| ShapeRecord::Straight { dx, dy };
        ShapeDef {
            shape_id: 1,
            bounds: [0, 0, 2000, 1000],
            fill_styles: vec![FillStyle::solid(Rgba::new(255, 255, 255, 255))],
            line_styles: vec![],
            records: vec![
                ShapeRecord::Style(StyleChange {
                    move_x: Some(0),
                    move_y: Some(0),
                    fill1: Some(1),
                    ..Default::default()
                }),
                straight(2000, 0),
                straight(0, 1000),
                straight(-2000, 0),
                straight(0, -1000),
                ShapeRecord::End,
            ],
            shape_version: 1,
            edge_bounds: None,
            shape_flags: 0,
        }
    }

    #[test]
    fn imports_rect_and_path() {
        let rect = svg_to_shapes(
            "<svg viewBox=\"0 0 100 50\"><rect x=\"0\" y=\"0\" width=\"100\" height=\"50\" fill=\"white\"/></svg>",
        )
        .unwrap();
        assert_eq!(rect[0].fill_styles[0].color.unwrap().r, 255);
        let path = svg_to_shapes(
            "<svg><path d=\"M 0 0 L 100 0 L 100 100 L 0 100 Z\" fill=\"#ffffff\"/></svg>",
        )
        .unwrap();
        assert_eq!(path[0].bounds, [0, 0, 2000, 2000]);
    }

    #[test]
    fn exported_svg_reimports_to_equal_geometry() {
        let svg = shape_to_svg(&square_shape(), DEFAULT_SCALE, None);
        let shapes = svg_to_shapes(&svg).unwrap();
        assert_eq!(shapes[0].bounds, [0, 0, 2000, 1000]);
    }

    #[test]
    fn tokenizer_matches_number_grammar() {
        assert_eq!(tokenize_path("M1.5.5-2e3,4."), ["M", "1.5", ".5", "-2e3", "4."]);
        assert_eq!(tokenize_path("5e"), ["5", "e"]);
    }

    #[test]
    fn unsupported_commands_fail_loudly() {
        assert!(parse_path_d("M 0 0 A 5 5 0 0 1 10 10").is_err());
        assert!(parse_path_d("M 0 0 Z 5 5").is_err());
    }
}
