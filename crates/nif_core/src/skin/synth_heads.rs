//! Head parts cut from Fallout 4's own synth bodies, for a player who wears one of those bodies under clothes. A garment
//! takes the whole naked body off, and with it the Gen 1 skull and the Gen 2 collar its head stands on.

use crate::model::{NifBlock, NifFile, NifValue};
use crate::skin_retarget::closest_on_triangle;

/// Data-relative folder of [`SYNTH_HEADS`].
pub const SYNTH_HEADS_DIR: &str = "Meshes/FusionFramework/Synths";

const MALE: &str = "meshes/actors/character/characterassets/malebody.nif";
const FEMALE: &str = "meshes/actors/character/characterassets/femalebody.nif";
const GEN1_BODY: &str = "meshes/actors/synths/synthgen1body.nif";
const GEN2_BODY: &str = "meshes/actors/synths/synthgen2body.nif";
const GEN2_HEAD: [&str; 2] = ["meshes/actors/synths/synthgen2head1.nif", "meshes/actors/synths/synthgen2headrear.nif"];

/// What a garment made for the human neck leaves open, a margin that ends under its skin, and the floor of the socket the
/// neck stands in, 17.3 below the head's origin: a Gen 1 neck does not fill it.
const COLLAR: [[f64; 2]; 3] = [[-7.0, 7.0], [-9.0, 6.5], [-18.0, f64::INFINITY]];
/// How deep the piece ends under the human skin.
const TUCK: f64 = 0.25;
/// From the synth head, over how far the piece bends to the human surface.
const BEND: f64 = 2.0;

pub struct SynthHead {
    pub file: &'static str,
    pub source: &'static str,
    pub shape: &'static str,
    pub piece: Piece,
}

pub enum Piece {
    /// One dismemberment segment as it is.
    Segment(usize),
    /// The skin around the neck, fitted to the opening of this human body.
    Collar(&'static str),
}

pub const SYNTH_HEADS: &[SynthHead] = &[
    SynthHead { file: "SynthGen1Skull.nif", source: GEN1_BODY, shape: "SynthLoPoly:0", piece: Piece::Segment(1) },
    SynthHead { file: "SynthGen2NeckMale.nif", source: GEN2_BODY, shape: "Body:0", piece: Piece::Collar(MALE) },
    SynthHead { file: "SynthGen2NeckFemale.nif", source: GEN2_BODY, shape: "Body:0", piece: Piece::Collar(FEMALE) },
];

/// Cuts one of [`SYNTH_HEADS`], `load` giving each data-relative NIF.
pub fn synth_head(head: &SynthHead, load: impl Fn(&str) -> Result<NifFile, String>) -> Result<NifFile, String> {
    let load = |member: &str| {
        let mut nif = load(member).map_err(|e| format!("{member}: {e}"))?;
        nif.inflate_geometry();
        Ok::<_, String>(nif)
    };
    let mut nif = load(head.source)?;
    let left = super::first_person::cut_shapes(&mut nif, |shape, _, triangles, _| {
        if !matches!(shape.get_field("Name"), Some(NifValue::String(name)) if name.trim_end_matches('\0') == head.shape) {
            return Vec::new();
        }
        if let Piece::Segment(index) = head.piece {
            return segment(shape.get_field("Segment"), index).collect();
        }
        let vertices = vertices(shape.get_field("Vertex Data"));
        let inside = |v: &u32| vertices[*v as usize].iter().zip(COLLAR).all(|(c, [low, high])| (low..=high).contains(c));
        (0..triangles.len()).filter(|t| triangles[*t].iter().all(inside)).collect()
    });
    if !left {
        return Err(format!("{} has no {} to cut", head.source, head.shape));
    }
    if let Piece::Collar(body) = head.piece {
        let mut synth = Vec::new();
        for member in GEN2_HEAD {
            synth.extend(shapes(&load(member)?).flat_map(|shape| vertices(shape.get_field("Vertex Data"))));
        }
        tuck_under(&mut nif, &skin(&load(body)?), &synth);
    }
    nif.blocks[0].set_field("Name", NifValue::String(head.file.to_string()));
    nif.rebuild_header();
    Ok(nif)
}

type Point = [f64; 3];

fn point(value: Option<&NifValue>) -> Point {
    match value {
        Some(NifValue::Vec3(v)) => v.map(f64::from),
        Some(NifValue::Struct(f)) => ["x", "y", "z"].map(|k| crate::model::value_f64(f.get(k)).unwrap_or(0.0)),
        _ => [0.0; 3],
    }
}

fn dot(a: Point, b: Point) -> f64 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

fn sub(a: Point, b: Point) -> Point {
    std::array::from_fn(|i| a[i] - b[i])
}

fn vertices(data: Option<&NifValue>) -> Vec<Point> {
    let Some(NifValue::Array(items)) = data else { return Vec::new() };
    items.iter().map(|item| if let NifValue::Struct(f) = item { point(f.get("Vertex")) } else { [0.0; 3] }).collect()
}

fn triangles(data: Option<&NifValue>) -> Vec<[usize; 3]> {
    let Some(NifValue::Array(items)) = data else { return Vec::new() };
    items.iter().map(|item| if let NifValue::Struct(f) = item { ["v1", "v2", "v3"].map(|k| f.get(k).map_or(0, |v| v.as_i64() as usize)) } else { [0; 3] }).collect()
}

fn segment(segments: Option<&NifValue>, index: usize) -> std::ops::Range<usize> {
    let Some(NifValue::Array(items)) = segments else { return 0..0 };
    let Some(NifValue::Struct(f)) = items.get(index) else { return 0..0 };
    let read = |key: &str| f.get(key).map_or(0, |v| v.as_i64() as usize);
    read("Start Index") / 3..read("Start Index") / 3 + read("Num Primitives")
}

fn shapes(nif: &NifFile) -> impl Iterator<Item = &NifBlock> {
    nif.blocks.iter().filter(|b| b.type_name.ends_with("TriShape"))
}

fn skin(body: &NifFile) -> Vec<[Point; 3]> {
    shapes(body)
        .flat_map(|shape| {
            let vertices = vertices(shape.get_field("Vertex Data"));
            triangles(shape.get_field("Triangles")).into_iter().map(move |t| t.map(|v| vertices[v]))
        })
        .collect()
}

/// How deep `p` lies under the nearest triangle of `skin`, and that triangle's normal.
fn depth(p: Point, skin: &[[Point; 3]]) -> (f64, Point) {
    let (mut best, mut found) = (f64::INFINITY, (0.0, [0.0; 3]));
    for t @ [a, b, c] in skin {
        let offset = sub(p, closest_on_triangle(p, t).0);
        if dot(offset, offset) < best {
            best = dot(offset, offset);
            let (u, v) = (sub(*b, *a), sub(*c, *a));
            let n = [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]];
            let n = n.map(|c| c / dot(n, n).sqrt().max(1e-9));
            found = (-dot(offset, n), n);
        }
    }
    found
}

/// Where the piece stands out of the human skin it goes under that skin; what the synth head stands on stays.
fn tuck_under(piece: &mut NifFile, skin: &[[Point; 3]], head: &[Point]) {
    for shape in piece.blocks.iter_mut().filter(|b| b.type_name.ends_with("TriShape")) {
        let points = vertices(shape.get_field("Vertex Data"));
        let Some(NifValue::Array(items)) = shape.fields.get_mut("Vertex Data") else { continue };
        for (item, p) in items.iter_mut().zip(points) {
            let away = head.iter().map(|h| dot(sub(p, *h), sub(p, *h))).fold(f64::INFINITY, f64::min).sqrt();
            let (deep, n) = depth(p, skin);
            let by = (TUCK - deep).max(0.0) * (away / BEND).min(1.0);
            if let NifValue::Struct(f) = item {
                f.insert("Vertex".into(), NifValue::Vec3(std::array::from_fn(|i| (p[i] - n[i] * by) as f32)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// With `FO4_EXTRACTED_DIR` set (and `SYNTH_HEADS_OUT` to keep the meshes).
    #[test]
    fn cuts_the_synth_heads() {
        let Some(root) = std::env::var_os("FO4_EXTRACTED_DIR") else { return };
        for head in SYNTH_HEADS {
            let mut nif = synth_head(head, |member| NifFile::load(Path::new(&root).join(member)).map_err(|e| e.to_string())).unwrap();
            if let Some(out) = std::env::var_os("SYNTH_HEADS_OUT") {
                nif.save(Some(Path::new(&out).join(head.file))).unwrap();
            }
            // The game takes the first shape right under the root.
            let Some(NifValue::Array(children)) = nif.blocks[0].get_field("Children") else { panic!("no children") };
            let shapes: Vec<_> = children.iter().filter_map(|c| if let NifValue::Ref(id) = c { nif.blocks.get(*id as usize) } else { None }).filter(|b| b.type_name.ends_with("TriShape")).collect();
            assert_eq!(shapes.len(), 1, "{}", head.file);
            let points = vertices(shapes[0].get_field("Vertex Data"));
            let top = points.iter().map(|p| p[2]).fold(f64::NEG_INFINITY, f64::max);
            assert_eq!(top > 5.0, head.file == "SynthGen1Skull.nif", "{} ends at {top}", head.file);
            if let Piece::Segment(_) = head.piece {
                continue;
            }
            // Past both human neck openings (12.5 below the head's origin in front, 5.3 to the sides).
            assert!(points.iter().any(|p| p[2] < -12.5 && p[1] > 3.0), "{}", head.file);
            assert!(points.iter().any(|p| p[2] < -17.0 && p[0].abs() < 1.0), "{} has no floor", head.file);
            assert!(points.iter().any(|p| p[0] > 5.4) && points.iter().any(|p| p[0] < -5.4), "{}", head.file);
        }
    }
}
