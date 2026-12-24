//! `.swfproj` project files: declarative, code-free SWF authoring.
//!
//! A project is JSON naming the art (SVG files), the sprites whose timelines
//! that art animates on, what sits on the main timeline, the ActionScript 3
//! sources compiled into one `DoABC`, and which characters are exported under
//! an AS3 class name:
//!
//! ```json
//! {"canvas": [128, 24], "fps": 30, "background": "#000000",
//!  "shapes":  [{"id": 1, "svg": "star_empty.svg"}],
//!  "sprites": [{"id": 10, "frames": [{"label": "zero", "place": [{"depth": 1, "character": 1}]}]}],
//!  "stage":   [{"place": [{"depth": 1, "character": 10, "name": "starRow"}]}],
//!  "scripts": ["MyStarRow.as"], "exports": [{"character": 10, "class": "MyStarRow"}]}
//! ```
//!
//! Without `scripts`, each export gets a synthesized empty `MovieClip`
//! subclass. With neither, the file has no `DoABC` and no `SymbolClass`. The
//! display list is cumulative, so re-placing an occupied depth is emitted as a
//! PlaceObject2 move. `x`/`y` are pixels.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde_json::{Map, Value};

use crate::container::Signature;
use crate::parser::{SwfDocument, SwfHeader, build_document as populate_document};
use crate::shapes::{ShapeDef, ShapeRecord};
use crate::svg_io::svg_to_shapes;
use crate::tags::{
    DefineShapeTag, DefineSprite, FileAttributes, PlaceObject2, RawTag, SHAPE_TAG_FOR_VERSION,
    SwfTag, TAG_DO_ABC, shape_version,
};
use crate::types::{Matrix, Rect, Res, Rgba, TWIPS_PER_PIXEL};

pub const DEFAULT_CANVAS: [i64; 2] = [550, 400];
pub const DEFAULT_FPS: f64 = 30.0;
pub const DEFAULT_BACKGROUND: &str = "#333333";
pub const DEFAULT_VERSION: u8 = 17;

pub fn load_project_file(path: impl AsRef<Path>) -> Res<SwfDocument> {
    let path = path.as_ref();
    let text = source_vfs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let project: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    build_document(&project, path.parent().unwrap_or(Path::new(".")))
}

fn object<'a>(value: &'a Value, context: &str) -> Res<&'a Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| format!("{context} entry must be an object: {value}"))
}

fn require<'a>(map: &'a Map<String, Value>, key: &str, context: &str) -> Res<&'a Value> {
    map.get(key).ok_or_else(|| {
        format!(
            "{context} entry is missing required key '{key}': {}",
            Value::Object(map.clone())
        )
    })
}

fn require_str<'a>(map: &'a Map<String, Value>, key: &str, context: &str) -> Res<&'a str> {
    require(map, key, context)?
        .as_str()
        .ok_or_else(|| format!("{context} key '{key}' must be a string"))
}

fn require_id(map: &Map<String, Value>, key: &str, context: &str) -> Res<u16> {
    let v = require(map, key, context)?;
    v.as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .ok_or_else(|| format!("{context} key '{key}' must be an integer 0-65535, got {v}"))
}

fn list<'a>(map: &'a Map<String, Value>, key: &str) -> Res<&'a [Value]> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(a)) => Ok(a),
        Some(other) => Err(format!("'{key}' must be a list, got {other}")),
    }
}

fn number(map: &Map<String, Value>, key: &str, default: f64) -> Res<f64> {
    match map.get(key) {
        None => Ok(default),
        Some(v) => v.as_f64().ok_or_else(|| format!("'{key}' must be a number, got {v}")),
    }
}

/// Assemble a writable document from a parsed project. `base_dir` roots relative SVG and script paths.
pub fn build_document(project: &Value, base_dir: &Path) -> Res<SwfDocument> {
    let project = object(project, "project")?;
    if project.get("editor_mode").and_then(Value::as_str) == Some("binary") {
        return Err("Binary SWF edit sessions must be exported from the SWF editor; packing would discard opaque tags".into());
    }
    let canvas = match project.get("canvas") {
        None => DEFAULT_CANVAS,
        Some(v) => match v.as_array().map(|a| a.iter().map(Value::as_i64).collect::<Vec<_>>()) {
            Some(c) if c.len() == 2 && c.iter().all(Option::is_some) => {
                [c[0].unwrap_or(0), c[1].unwrap_or(0)]
            }
            _ => return Err(format!("canvas must be two integers, got {v}")),
        },
    };
    let exports = list(project, "exports")?;

    let mut definitions = Vec::new();
    let mut declared: HashMap<u16, &str> = HashMap::new();
    for entry in list(project, "shapes")? {
        definitions.push(shape_tag(object(entry, "shape")?, base_dir, &mut declared)?);
    }
    for entry in list(project, "sprites")? {
        definitions.push(sprite_tag(object(entry, "sprite")?, &mut declared)?);
    }

    for export in exports {
        let export = object(export, "export")?;
        let character = require_id(export, "character", "export")?;
        if character != 0 && !declared.contains_key(&character) {
            return Err(format!(
                "export {:?} names undefined character {character}",
                require_str(export, "class", "export")?
            ));
        }
    }

    let inline_sources = project.get("script_sources").and_then(Value::as_object);
    let mut sources = Vec::new();
    for entry in list(project, "scripts")? {
        let name = entry.as_str().ok_or("scripts entries must be strings")?;
        sources.push(match inline_sources.and_then(|m| m.get(name)) {
            Some(text) => text.as_str().ok_or("script_sources values must be strings")?.to_string(),
            None => {
                let path = base_dir.join(name);
                source_vfs::read_to_string(&path)
                    .map_err(|_| format!("script '{name}' not found at {}", path.display()))?
            }
        });
    }

    let default_stage = [Value::Object(Map::new())];
    let stage_frames: &[Value] = match list(project, "stage")? {
        [] => &default_stage,
        frames => frames,
    };
    let mut stage_tags = timeline_tags(stage_frames, &declared)?;
    if !exports.is_empty() || !sources.is_empty() {
        let export_maps = exports.iter().map(|e| object(e, "export")).collect::<Res<Vec<_>>>()?;
        let class_names = export_maps
            .iter()
            .map(|e| require_str(e, "class", "export").map(str::to_string))
            .collect::<Res<Vec<_>>>()?;
        let abc = if sources.is_empty() {
            crate::build_movieclip_class_doabc(&class_names)?
        } else {
            let defined = crate::compile_as3_class_names(&sources)?;
            let missing: Vec<&String> = class_names.iter().filter(|n| !defined.contains(n)).collect();
            if !missing.is_empty() {
                let mut sorted = defined.clone();
                sorted.sort();
                return Err(format!(
                    "exports name {missing:?} but the compiled ActionScript defines {sorted:?}; a SymbolClass entry with no class behind it is a binding the engine cannot construct"
                ));
            }
            crate::compile_as3_do_abc(&sources)?
        };

        // DoABC must precede the SymbolClass that binds its classes, and both
        // must land before the first ShowFrame or frame 1 starts with nothing
        // registered.
        let at = stage_tags
            .iter()
            .position(|t| matches!(t, SwfTag::ShowFrame))
            .unwrap_or(stage_tags.len());
        if !exports.is_empty() {
            let symbols = export_maps
                .iter()
                .zip(class_names)
                .map(|(e, name)| Ok((require_id(e, "character", "export")?, name)))
                .collect::<Res<Vec<_>>>()?;
            stage_tags.insert(at, SwfTag::SymbolClass(symbols));
        }
        stage_tags.insert(at, SwfTag::Raw(RawTag { tag_id: TAG_DO_ABC, data: abc }));
    }

    let background = project
        .get("background")
        .map_or(Ok(DEFAULT_BACKGROUND), |v| v.as_str().ok_or("background must be a hex string"))?;
    let mut tags = vec![
        SwfTag::FileAttributes(FileAttributes {
            action_script3: !exports.is_empty() || !sources.is_empty(),
            ..FileAttributes::default()
        }),
        SwfTag::SetBackgroundColor(Rgba::from_hex(background, 255)?),
    ];
    tags.extend(definitions);
    tags.extend(stage_tags);
    tags.push(SwfTag::End);

    let version = match project.get("version") {
        None => DEFAULT_VERSION,
        Some(v) => v
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .ok_or_else(|| format!("version must be 0-255, got {v}"))?,
    };
    let mut doc = SwfDocument::new(SwfHeader {
        compression: Signature::Zlib,
        version,
        file_length: 0,
        frame_size: Rect {
            xmin: 0,
            xmax: canvas[0] * TWIPS_PER_PIXEL,
            ymin: 0,
            ymax: canvas[1] * TWIPS_PER_PIXEL,
        },
        fps: number(project, "fps", DEFAULT_FPS)?,
        frame_count: u16::try_from(stage_frames.len()).map_err(|_| "too many stage frames")?,
    });
    populate_document(&mut doc, tags);
    Ok(doc)
}

fn claim<'a>(declared: &mut HashMap<u16, &'a str>, id: u16, kind: &'a str) -> Res<u16> {
    if let Some(existing) = declared.get(&id) {
        return Err(format!("character id {id} is already defined as a {existing}"));
    }
    declared.insert(id, kind);
    Ok(id)
}

fn shape_tag(
    entry: &Map<String, Value>,
    base_dir: &Path,
    declared: &mut HashMap<u16, &str>,
) -> Res<SwfTag> {
    let character_id = claim(declared, require_id(entry, "id", "shape")?, "shape")?;
    if let Some(data) = entry.get("tag_data") {
        let tag_id = match entry.get("tag_code") {
            None => 32,
            Some(v) => v.as_u64().and_then(|n| u16::try_from(n).ok()).unwrap_or(u16::MAX),
        };
        if shape_version(tag_id).is_none() {
            return Err(format!("shape {character_id} has invalid shape tag code {tag_id}"));
        }
        let engine = GeneralPurpose::new(
            &base64::alphabet::STANDARD,
            GeneralPurposeConfig::new()
                .with_decode_allow_trailing_bits(true)
                .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
        );
        let bytes = engine
            .decode(data.as_str().ok_or("tag_data must be a base64 string")?)
            .map_err(|e| format!("shape {character_id} tag_data is not valid base64: {e}"))?;
        let tag = DefineShapeTag::parse(&bytes, tag_id)?;
        if tag.shape.shape_id != character_id {
            return Err(format!("shape {character_id} payload has a different character ID"));
        }
        return Ok(SwfTag::DefineShape(tag));
    }
    let svg_path = base_dir.join(require_str(entry, "svg", "shape")?);
    let text = source_vfs::read_to_string(&svg_path)
        .map_err(|e| format!("read {}: {e}", svg_path.display()))?;
    let shapes = svg_to_shapes(&text)?;
    if shapes.is_empty() {
        return Err(format!("{} defines no drawable shapes", svg_path.display()));
    }
    let shape = merge_shapes(&shapes, character_id);
    Ok(SwfTag::DefineShape(DefineShapeTag {
        tag_id: SHAPE_TAG_FOR_VERSION[shape.shape_version as usize],
        shape,
    }))
}

/// Fold every drawable in one SVG into a single character. Each sub-shape opens
/// with an absolute moveto, so runs concatenate without a joining edge; only the
/// style indices are rebased onto the merged tables.
pub fn merge_shapes(shapes: &[ShapeDef], character_id: u16) -> ShapeDef {
    let mut fill_styles = Vec::new();
    let mut line_styles = Vec::new();
    let mut records = Vec::new();
    for shape in shapes {
        let (fill_offset, line_offset) = (fill_styles.len() as i64, line_styles.len() as i64);
        fill_styles.extend(shape.fill_styles.iter().cloned());
        line_styles.extend(shape.line_styles.iter().cloned());
        for record in &shape.records {
            match record {
                ShapeRecord::End => {}
                ShapeRecord::Style(sc) => {
                    let mut sc = sc.clone();
                    sc.fill0 = rebase(sc.fill0, fill_offset);
                    sc.fill1 = rebase(sc.fill1, fill_offset);
                    sc.line = rebase(sc.line, line_offset);
                    records.push(ShapeRecord::Style(sc));
                }
                other => records.push(other.clone()),
            }
        }
    }
    records.push(ShapeRecord::End);
    let pick = |i: usize, f: fn(i64, i64) -> i64| {
        shapes.iter().map(|s| s.bounds[i]).reduce(f).unwrap_or(0)
    };
    ShapeDef {
        shape_id: character_id,
        bounds: [pick(0, i64::min), pick(1, i64::min), pick(2, i64::max), pick(3, i64::max)],
        fill_styles,
        line_styles,
        records,
        shape_version: shapes.iter().map(|s| s.shape_version).max().unwrap_or(1),
        edge_bounds: None,
        shape_flags: 0,
    }
}

/// Shift a 1-based style index onto the merged table; 0 means "no style".
fn rebase(index: Option<i64>, offset: i64) -> Option<i64> {
    index.map(|i| if i == 0 { 0 } else { i + offset })
}

fn sprite_tag(entry: &Map<String, Value>, declared: &mut HashMap<u16, &str>) -> Res<SwfTag> {
    let sprite_id = claim(declared, require_id(entry, "id", "sprite")?, "sprite")?;
    let frames = require(entry, "frames", "sprite")?
        .as_array()
        .ok_or("sprite frames must be a list")?;
    let mut tags = timeline_tags(frames, declared)?;
    tags.push(SwfTag::End);
    Ok(SwfTag::DefineSprite(DefineSprite {
        sprite_id,
        frame_count: u16::try_from(frames.len()).map_err(|_| "too many sprite frames")?,
        tags,
    }))
}

fn timeline_tags(frames: &[Value], declared: &HashMap<u16, &str>) -> Res<Vec<SwfTag>> {
    let mut tags = Vec::new();
    let mut occupied: HashSet<u16> = HashSet::new();
    for frame in frames {
        let frame = object(frame, "frame")?;
        if let Some(label) = frame.get("label").and_then(Value::as_str).filter(|l| !l.is_empty()) {
            tags.push(SwfTag::FrameLabel(label.to_string()));
        }
        for depth in list(frame, "remove")? {
            let depth = depth
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .ok_or_else(|| format!("remove depth must be 0-65535, got {depth}"))?;
            tags.push(SwfTag::RemoveObject2 { depth });
            occupied.remove(&depth);
        }
        for placement in list(frame, "place")? {
            let placement = object(placement, "placement")?;
            let depth = require_id(placement, "depth", "placement")?;
            let character = require_id(placement, "character", "placement")?;
            if !declared.contains_key(&character) {
                return Err(format!("placement at depth {depth} names undefined character {character}"));
            }
            tags.push(SwfTag::PlaceObject2(PlaceObject2 {
                depth,
                character_id: Some(character),
                matrix: Some(placement_matrix(placement)?),
                name: placement.get("name").and_then(Value::as_str).map(str::to_string),
                color_transform: placement
                    .get("color_transform")
                    .map(|v| from_hex(v.as_str().ok_or("color_transform must be a hex string")?))
                    .transpose()?,
                move_: occupied.contains(&depth),
                ..PlaceObject2::default()
            }));
            occupied.insert(depth);
        }
        tags.push(SwfTag::ShowFrame);
    }
    Ok(tags)
}

fn placement_matrix(placement: &Map<String, Value>) -> Res<Matrix> {
    if let Some(m) = placement.get("matrix") {
        let m = object(m, "matrix")?;
        let mut matrix = Matrix::default();
        for (key, value) in m {
            let n = value.as_f64().ok_or_else(|| format!("matrix '{key}' must be a number"))?;
            match key.as_str() {
                "scale_x" => matrix.scale_x = n,
                "scale_y" => matrix.scale_y = n,
                "rotate_skew_0" => matrix.rotate_skew_0 = n,
                "rotate_skew_1" => matrix.rotate_skew_1 = n,
                "translate_x" => matrix.translate_x = n as i64,
                "translate_y" => matrix.translate_y = n as i64,
                other => return Err(format!("unexpected matrix key '{other}'")),
            }
        }
        return Ok(matrix);
    }
    let twips = |key| number(placement, key, 0.0).map(|v| (v * TWIPS_PER_PIXEL as f64).round_ties_even() as i64);
    Ok(Matrix {
        scale_x: number(placement, "scale_x", 1.0)?,
        scale_y: number(placement, "scale_y", 1.0)?,
        translate_x: twips("x")?,
        translate_y: twips("y")?,
        ..Matrix::default()
    })
}

fn from_hex(text: &str) -> Res<Vec<u8>> {
    let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !digits.len().is_multiple_of(2) {
        return Err(format!("odd-length hex string {text:?}"));
    }
    digits
        .chunks(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok())
                .ok_or_else(|| format!("non-hex digit in {text:?}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_svg(dir: &Path, name: &str) {
        std::fs::write(
            dir.join(name),
            "<svg><rect x=\"0\" y=\"0\" width=\"10\" height=\"10\" fill=\"#ff0000\"/></svg>",
        )
        .unwrap();
    }

    #[test]
    fn builds_document_with_move_on_replaced_depth() {
        let dir = tempfile::tempdir().unwrap();
        write_svg(dir.path(), "a.svg");
        let project = json!({
            "canvas": [128, 24], "fps": 30,
            "shapes": [{"id": 1, "svg": "a.svg"}],
            "sprites": [{"id": 10, "frames": [
                {"label": "zero", "place": [{"depth": 1, "character": 1}]},
                {"place": [{"depth": 1, "character": 1, "x": 5}]}]}],
            "stage": [{"place": [{"depth": 1, "character": 10, "name": "row"}]}]
        });
        let doc = build_document(&project, dir.path()).unwrap();
        assert_eq!(doc.header.frame_size.width_px(), 128);
        assert_eq!(doc.header.frame_count, 1);
        assert_eq!(doc.shapes.len(), 1);
        let sprite = &doc.sprites[&10];
        assert_eq!(sprite.timeline.frame_count(), 2);
        assert_eq!(sprite.timeline.frames[0].label.as_deref(), Some("zero"));
        let SwfTag::DefineSprite(def) = doc.tags.iter().find(|t| matches!(t, SwfTag::DefineSprite(_))).unwrap() else {
            unreachable!()
        };
        let moves: Vec<bool> = def
            .tags
            .iter()
            .filter_map(|t| if let SwfTag::PlaceObject2(p) = t { Some(p.move_) } else { None })
            .collect();
        assert_eq!(moves, [false, true]);
    }

    #[test]
    fn exports_without_scripts_synthesize_classes_before_symbol_class() {
        let dir = tempfile::tempdir().unwrap();
        write_svg(dir.path(), "a.svg");
        let project = json!({
            "shapes": [{"id": 1, "svg": "a.svg"}],
            "stage": [{"place": [{"depth": 1, "character": 1}]}],
            "exports": [{"character": 1, "class": "StarIcon"}]
        });
        let doc = build_document(&project, dir.path()).unwrap();
        let codes: Vec<u16> = doc
            .tags
            .iter()
            .map(|t| crate::tags::write_tag(t).unwrap().0)
            .collect();
        let abc = codes.iter().position(|&c| c == TAG_DO_ABC).unwrap();
        let sym = codes.iter().position(|&c| c == crate::tags::TAG_SYMBOL_CLASS).unwrap();
        let show = codes.iter().position(|&c| c == crate::tags::TAG_SHOW_FRAME).unwrap();
        assert!(abc < sym && sym < show);
        assert_eq!(doc.symbols, [(1, "StarIcon".to_string())]);
    }

    #[test]
    fn rejects_bad_projects() {
        let dir = tempfile::tempdir().unwrap();
        write_svg(dir.path(), "a.svg");
        let base = dir.path();
        let undefined_export = json!({"exports": [{"character": 7, "class": "X"}]});
        assert!(build_document(&undefined_export, base).unwrap_err().contains("undefined character 7"));
        let duplicate = json!({"shapes": [{"id": 1, "svg": "a.svg"}, {"id": 1, "svg": "a.svg"}]});
        assert!(build_document(&duplicate, base).unwrap_err().contains("already defined"));
        let missing_key = json!({"shapes": [{"svg": "a.svg"}]});
        assert!(build_document(&missing_key, base).unwrap_err().contains("missing required key 'id'"));
        let binary = json!({"editor_mode": "binary"});
        assert!(build_document(&binary, base).unwrap_err().contains("Binary SWF"));
    }

    #[test]
    fn merge_rebases_style_indices() {
        let one = svg_to_shapes("<svg><rect width=\"1\" height=\"1\" fill=\"#ff0000\"/><rect width=\"2\" height=\"2\" fill=\"#00ff00\"/></svg>").unwrap();
        let merged = merge_shapes(&one, 5);
        assert_eq!(merged.fill_styles.len(), 2);
        let fill1: Vec<Option<i64>> = merged
            .records
            .iter()
            .filter_map(|r| if let ShapeRecord::Style(s) = r { Some(s.fill1) } else { None })
            .collect();
        assert_eq!(fill1[0], Some(1));
        assert_eq!(fill1[2], Some(2));
        assert!(matches!(merged.records.last(), Some(ShapeRecord::End)));
    }
}
