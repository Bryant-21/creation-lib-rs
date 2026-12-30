//! Dev harness: what the combined shapes of exterior clusters cost to draw, for a plugin's own group files.
//! One JSON line per 3x3 cluster. Run it once on the shipped plugin and once on a stamped scratch copy.
//! `ROWS=<file>` also writes one JSON line per shape of the 5x5 cells, by its combined object ID.
//!
//! `draw_stats <plugin> <world hex> <x,y>[ <x,y>...] [--loose <dir>...] [--archive <ba2>...]`
//! `draw_stats --census <ba2>...` counts shader flags over every NIF of the archives instead, one line on stderr
//! per shape with the local map bit; `--materials <ba2>...` counts the same two switches over their BGSMs.
//! `draw_stats --listed <plugin> <ba2> <vis dir>` tells how many interior combined shapes of each kind the
//! plugin's tomes list.
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use bsarchive_native::ArchiveReader;
use nif_core_native::model::{NifBlock, NifFile, NifValue};
use previs_native::assets::AssetResolver;
use previs_native::plugin::{Plugin, read_u32};
use rayon::prelude::*;

const SHAPES: [&str; 3] = ["BSTriShape", "BSMeshLODTriShape", "BSSubIndexTriShape"];
const CAST_SHADOWS: u64 = 1 << 9;
const LOCAL_MAP_CLEAR: u64 = 1 << 20;
const DOUBLE_SIDED: u64 = 1 << 36;
// The game gives shapes with one of these no shadow pass.
const NEVER_IN_SHADOW: u64 = 1 << 2 | 1 << 15 | 1 << 26 | 1 << 27;
const VERTEX_LIMIT: u64 = 0xFFFE;
/// The game gives a combined shape past this radius the distant-LOD fade range.
const DISTANT_RADIUS: f64 = 2048.0;

fn hash(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn uint(block: &NifBlock, name: &str) -> u64 {
    block.get_field(name).map_or(0, |v| v.as_i64() as u64)
}

fn reference(value: Option<&NifValue>) -> Option<usize> {
    match value {
        Some(NifValue::Ref(r)) if *r >= 0 => Some(*r as usize),
        _ => None,
    }
}

fn number(value: Option<&NifValue>) -> u64 {
    value.map_or(0, |v| v.as_i64() as u64)
}

fn radius(block: &NifBlock) -> f64 {
    match block.get_field("Bounding Sphere") {
        Some(NifValue::Struct(sphere)) => match sphere.get("Radius") {
            Some(NifValue::Float(r)) => *r,
            _ => 0.0,
        },
        _ => 0.0,
    }
}

struct Shape {
    key: String,
    flags: u64,
    lighting: bool,
    blended: bool,
    tested: bool,
    mesh_lod: bool,
    triangles: u64,
    vertices: u64,
    source_vertices: u64,
    instances: u64,
    radius: f64,
    center: [f64; 3],
    merge_instanced: bool,
    /// Every piece the main pass draws (source geometry, placement, flags without the shadow one, alpha) as a sum of
    /// hashes, so two builds of a CELL compare equal exactly when they draw the same pieces in whatever shapes.
    pieces: u64,
    /// The same for the pieces that cast: geometry, placement, sides and alpha test.
    casting_pieces: u64,
    /// Triangles each level submits once padded to the index alignment the engine picks.
    submitted: u64,
}

impl Shape {
    fn casts(&self) -> bool {
        self.lighting && self.flags & CAST_SHADOWS != 0 && self.flags & NEVER_IN_SHADOW == 0 && !self.blended
    }
}

/// The index alignment the game picks for merged instances and the padding
/// it applies with it. `sources` are (instances, triangles per level).
fn padded_triangles(sources: &[(u64, [u64; 3])], total: u64) -> u64 {
    let (mut draws, mut wanted) = (0, 0);
    for level in 0..3 {
        for (count, triangles) in sources {
            let n = triangles[level];
            if n == 0 {
                continue;
            }
            draws += count;
            let mut alignment = 16;
            loop {
                alignment *= 2;
                if n.next_multiple_of(alignment) > n.next_multiple_of(16) {
                    break;
                }
            }
            wanted += count * (alignment / 2);
        }
    }
    let average = wanted / draws.max(1);
    let mut best = 16;
    while best < average {
        best *= 2;
    }
    if best < 32 && total > 0x800 {
        best = 32;
    }
    sources.iter().flat_map(|(count, triangles)| triangles.iter().map(move |n| count * n.next_multiple_of(best))).sum()
}

fn shapes(nif: &NifFile) -> Vec<Shape> {
    let mut found = Vec::new();
    for block in nif.blocks.iter().filter(|b| SHAPES.contains(&b.type_name.as_str())) {
        let Some(shader) = reference(block.get_field("Shader Property")).map(|id| &nif.blocks[id]) else { continue };
        let flags = uint(shader, "Shader Flags 1") | uint(shader, "Shader Flags 2") << 32;
        let alpha = reference(block.get_field("Alpha Property")).map(|id| &nif.blocks[id]);
        let (alpha_flags, threshold) = alpha.map_or((0, 0), |a| (uint(a, "Flags"), uint(a, "Threshold")));
        let name = match shader.get_field("Name") {
            Some(NifValue::String(name)) if !name.is_empty() => name.to_ascii_lowercase(),
            _ => reference(shader.get_field("Texture Set"))
                .map_or(String::new(), |id| format!("{:?}", nif.blocks[id].get_field("Textures"))),
        };
        let packed = match block.get_field("Extra Data List") {
            Some(NifValue::Array(ids)) => ids.iter().find_map(|id| {
                reference(Some(id)).map(|id| &nif.blocks[id]).filter(|b| b.type_name.starts_with("BSPackedCombined"))
            }),
            _ => None,
        };
        let mut sources = Vec::new();
        let (mut instances, mut source_vertices) = (0, 0);
        let (mut pieces, mut casting_pieces) = (0u64, 0u64);
        if let Some(NifValue::Array(data)) = packed.and_then(|p| p.get_field("Object Data")) {
            for (index, item) in data.iter().enumerate() {
                let NifValue::Struct(fields) = item else { continue };
                let count = number(fields.get("Num Combined"));
                instances += count;
                source_vertices += number(fields.get("Num Verts"));
                let geometry = match packed.and_then(|p| p.get_field("Object")) {
                    Some(NifValue::Array(objects)) => format!("{:?}", objects[index]),
                    _ => String::new(),
                };
                if let Some(NifValue::Array(placed)) = fields.get("Combined") {
                    for piece in placed {
                        let NifValue::Struct(piece) = piece else { continue };
                        let placement = format!("{geometry}{:?}", piece.get("Transform"));
                        let test = (alpha_flags & 0x200 != 0).then_some((alpha_flags, threshold));
                        if flags & LOCAL_MAP_CLEAR == 0 {
                            let palette = format!("{:?}", piece.get("Grayscale to Palette Scale"));
                            pieces = pieces.wrapping_add(hash(&(&placement, palette, flags & !CAST_SHADOWS, alpha_flags, threshold)));
                        }
                        casting_pieces = casting_pieces.wrapping_add(hash(&(&placement, flags & DOUBLE_SIDED, test)));
                    }
                }
                sources.push((count, [0, 1, 2].map(|level| number(fields.get(&format!("Tri Count LOD{level}"))))));
            }
        }
        let (vertices, triangles) = packed
            .map_or((uint(block, "Num Vertices"), uint(block, "Num Triangles")), |p| (uint(p, "Num Vertices"), uint(p, "Num Triangles")));
        // The game merges the instances of a shape only from this size on.
        let merge_instanced = vertices >= 0x40 && triangles >= 0x60 && sources.iter().any(|(count, _)| *count > 1);
        let leaf = packed.map_or((0, 0), |p| (uint(p, "Unknown Flags 1"), uint(p, "Unknown Flags 2")));
        let alpha_key = (alpha.is_some(), alpha_flags & 0x1FFF, threshold);
        found.push(Shape {
            key: format!("{:x}|{name}|{:x}|{alpha_key:?}|{leaf:?}", uint(block, "Vertex Desc"), flags & !(1 << 41)),
            flags,
            lighting: shader.type_name == "BSLightingShaderProperty",
            blended: alpha_flags & 1 != 0,
            tested: alpha_flags & 0x200 != 0,
            mesh_lod: block.type_name == "BSMeshLODTriShape",
            triangles,
            vertices,
            source_vertices,
            instances,
            radius: radius(block),
            center: match block.get_field("Translation") {
                Some(NifValue::Struct(v)) => ["x", "y", "z"].map(|axis| match v.get(axis) {
                    Some(NifValue::Float(value)) => *value,
                    _ => 0.0,
                }),
                _ => [0.0; 3],
            },
            merge_instanced,
            pieces,
            casting_pieces,
            submitted: if merge_instanced { padded_triangles(&sources, triangles) } else { triangles },
        });
    }
    found
}

fn archives(paths: &[PathBuf]) -> Vec<(String, Vec<u8>)> {
    paths
        .iter()
        .flat_map(|path| {
            let reader = ArchiveReader::open(path).unwrap();
            let names: Vec<String> = reader.list_files().into_iter().filter(|n| n.to_ascii_lowercase().ends_with(".nif")).collect();
            names.into_iter().filter_map(move |name| reader.read_file(&name).ok().map(|bytes| (name, bytes))).collect::<Vec<_>>()
        })
        .collect()
}

fn census(paths: &[PathBuf]) {
    for path in paths {
        let counts = archives(std::slice::from_ref(path))
            .par_iter()
            .map(|(name, bytes)| {
                let mut counts: BTreeMap<String, u64> = BTreeMap::new();
                let Ok(nif) = NifFile::from_bytes_raw_arrays(bytes, None) else {
                    *counts.entry("unreadable files".into()).or_default() += 1;
                    return counts;
                };
                *counts.entry("files".into()).or_default() += 1;
                for shape in shapes(&nif) {
                    let clear = shape.flags & LOCAL_MAP_CLEAR != 0;
                    if clear {
                        eprintln!("{}", serde_json::json!({ "file": name, "key": shape.key, "triangles": shape.triangles, "instances": shape.instances, "radius": shape.radius }));
                    }
                    for (label, matches) in [
                        ("shapes", true),
                        ("lighting", shape.lighting),
                        ("lighting, bit 9 clear", shape.lighting && shape.flags & CAST_SHADOWS == 0),
                        ("casting in a shadow pass", shape.casts()),
                        ("bit 20 set", clear),
                        ("bit 20 set and casting", clear && shape.casts()),
                        ("over 2048 radius", shape.radius > DISTANT_RADIUS),
                    ] {
                        *counts.entry(label.into()).or_default() += matches as u64;
                    }
                }
                counts
            })
            .reduce(BTreeMap::new, |mut a, b| {
                b.into_iter().for_each(|(k, v)| *a.entry(k).or_default() += v);
                a
            });
        println!("{}", serde_json::json!({ "archive": path.file_name().unwrap().to_string_lossy(), "counts": counts }));
    }
}

fn materials(paths: &[PathBuf]) {
    let mut counts: BTreeMap<(bool, bool), u64> = BTreeMap::new();
    for path in paths {
        let reader = ArchiveReader::open(path).unwrap();
        for name in reader.list_files().into_iter().filter(|n| n.to_ascii_lowercase().ends_with(".bgsm")) {
            let Ok(material) = materials_native::bgsm::parse(&reader.read_file(&name).unwrap()) else { continue };
            if material.HideSecret {
                eprintln!("{name} CastShadows={}", material.CastShadows);
            }
            *counts.entry((material.CastShadows, material.HideSecret)).or_default() += 1;
        }
    }
    println!("(CastShadows, HideSecret): {counts:?}");
}

fn listed(plugin: &Plugin, assets: &AssetResolver, vis: &Path) {
    let interiors: Vec<u32> = plugin
        .records_of(b"CELL")
        .filter(|cell| plugin.subrecords_at(cell).unwrap().first(b"DATA").is_some_and(|data| data[0] & 1 != 0))
        .map(|cell| cell.form_id)
        .collect();
    let counts = interiors
        .par_iter()
        .map(|&cell| {
            let mut counts: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
            let Ok(tome) = std::fs::read(vis.join(format!("{:08x}.uvd", cell & 0xFF_FFFF))) else { return counts };
            let ids: std::collections::HashSet<u32> =
                previs_native::umbra_tome::parse(&tome).unwrap().user_ids.unwrap_or_default().into_iter().collect();
            let mut index = 0;
            for mesh in mesh_ids(plugin, cell) {
                let path = format!("{}\\{:08X}_{mesh:08X}_OC.NIF", plugin.precombined_dir(cell), cell & 0xFF_FFFF);
                let Some(bytes) = assets.read(&path).unwrap() else { continue };
                for shape in shapes(&NifFile::from_bytes_raw_arrays(&bytes, None).unwrap()) {
                    let kind = match (shape.flags & LOCAL_MAP_CLEAR != 0, shape.casts()) {
                        (true, _) => "shadow only",
                        (false, true) => "drawn and casting",
                        (false, false) => "drawn, no shadow",
                    };
                    let entry = counts.entry(kind).or_default();
                    entry.0 += 1;
                    entry.1 += ids.contains(&(0xFD00_0000 | index)) as u64;
                    index += 1;
                }
            }
            counts
        })
        .reduce(BTreeMap::new, |mut a, b| {
            for (kind, (total, listed)) in b {
                let entry = a.entry(kind).or_default();
                entry.0 += total;
                entry.1 += listed;
            }
            a
        });
    println!("interior shapes (all, in the tome): {counts:?}");
}

/// Draws left when every key keeps one shape per `VERTEX_LIMIT` placed vertices.
fn joined<'a>(shapes: impl Iterator<Item = (u32, &'a Shape)>, class_mask: u32) -> u64 {
    let mut vertices: BTreeMap<(u32, &str), u64> = BTreeMap::new();
    for (mesh, shape) in shapes {
        *vertices.entry((mesh & class_mask, &shape.key)).or_default() += shape.vertices;
    }
    vertices.values().map(|v| v.div_ceil(VERTEX_LIMIT).max(1)).sum()
}

fn mesh_ids(plugin: &Plugin, cell: u32) -> Vec<u32> {
    let subrecords = plugin.subrecords_at(&plugin.record(cell).unwrap()).unwrap();
    let Some(xcri) = subrecords.first(b"XCRI") else { return Vec::new() };
    (0..read_u32(xcri, 0).unwrap() as usize).map(|i| read_u32(xcri, 8 + 4 * i).unwrap()).collect()
}

fn cluster(plugin: &Plugin, assets: &AssetResolver, world: u32, root: (i32, i32)) -> serde_json::Value {
    let (mut groups, mut missing, mut bytes_total, mut cells) = (0u64, 0u64, 0u64, 0u64);
    let mut per_cell: Vec<Vec<(u32, Shape)>> = Vec::new();
    for (x, y) in (-1..=1).flat_map(|x| (-1..=1).map(move |y| (root.0 + x, root.1 + y))) {
        for &cell in plugin.cells_at(world, x, y) {
            cells += 1;
            let read: Vec<_> = mesh_ids(plugin, cell)
                .into_par_iter()
                .map(|mesh| {
                    let path = format!("{}\\{:08X}_{mesh:08X}_OC.NIF", plugin.precombined_dir(cell), cell & 0xFF_FFFF);
                    let bytes = assets.read(&path).unwrap()?;
                    let nif = NifFile::from_bytes_raw_arrays(&bytes, None).unwrap();
                    Some((mesh, bytes.len() as u64, shapes(&nif)))
                })
                .collect();
            let mut found = Vec::new();
            for group in read {
                let Some((mesh, size, shapes)) = group else {
                    missing += 1;
                    continue;
                };
                groups += 1;
                bytes_total += size;
                found.extend(shapes.into_iter().map(|shape| (mesh, shape)));
            }
            per_cell.push(found);
        }
    }
    let all = || per_cell.iter().flatten().map(|(_, shape)| shape);
    let sum = |value: &dyn Fn(&Shape) -> u64| all().map(value).sum::<u64>();
    let count = |test: &dyn Fn(&Shape) -> bool| all().filter(|s| test(s)).count();
    let join = |mask: u32, test: &dyn Fn(&Shape) -> bool| -> u64 {
        per_cell.iter().map(|cell| joined(cell.iter().filter(|(_, s)| test(s)).map(|(m, s)| (*m, s)), mask)).sum()
    };
    let mut radii: Vec<f64> = all().map(|s| s.radius).collect();
    radii.sort_by(f64::total_cmp);
    let shapes = radii.len();
    serde_json::json!({
        "cluster": [root.0, root.1], "cells": cells, "groups": groups, "groups_without_file": missing, "nif_bytes": bytes_total,
        "shapes": shapes, "pieces": format!("{:016x}", all().fold(0u64, |sum, s| sum.wrapping_add(s.pieces))),
        "casting_pieces": format!("{:016x}", all().filter(|s| s.casts()).fold(0u64, |sum, s| sum.wrapping_add(s.casting_pieces))),
        "shadow_shapes": count(&Shape::casts),
        "effect": count(&|s| !s.lighting), "blended": count(&|s| s.blended), "alpha_tested": count(&|s| s.tested),
        "decal": count(&|s| s.flags & (3 << 26) != 0), "mesh_lod": count(&|s| s.mesh_lod),
        "no_shadow_flag": count(&|s| s.lighting && s.flags & CAST_SHADOWS == 0), "bit20": count(&|s| s.flags & LOCAL_MAP_CLEAR != 0),
        "merge_instanced": count(&|s| s.merge_instanced), "over_2048_radius": count(&|s| s.radius > DISTANT_RADIUS),
        "radius_median": radii.get(shapes / 2), "radius_p90": radii.get(shapes * 9 / 10),
        "instances": sum(&|s| s.instances), "triangles": sum(&|s| s.triangles), "submitted_triangles": sum(&|s| s.submitted),
        "shadow_triangles": sum(&|s| if s.casts() { s.triangles } else { 0 }),
        "placed_vertices": sum(&|s| s.vertices), "source_vertices": sum(&|s| s.source_vertices),
        "full_shapes": count(&|s| s.vertices > VERTEX_LIMIT * 9 / 10),
        "joined_all_classes": join(0, &|_| true),
        "joined_keep_non_occluder": join(0x8000_0000, &|_| true),
        "joined_keep_both_classes": join(0xC000_0000, &|_| true),
        "joined_shadow_keep_both": join(0xC000_0000, &Shape::casts),
    })
}

fn write_rows(plugin: &Plugin, assets: &AssetResolver, world: u32, root: (i32, i32), out: &mut impl std::io::Write) {
    for (x, y) in (-2..=2).flat_map(|x| (-2..=2).map(move |y| (root.0 + x, root.1 + y))) {
        for &cell in plugin.cells_at(world, x, y) {
            let mut index = 0;
            for mesh in mesh_ids(plugin, cell) {
                let path = format!("{}\\{:08X}_{mesh:08X}_OC.NIF", plugin.precombined_dir(cell), cell & 0xFF_FFFF);
                let Some(bytes) = assets.read(&path).unwrap() else { continue };
                for shape in shapes(&NifFile::from_bytes_raw_arrays(&bytes, None).unwrap()) {
                    let id = 0xFD00_0000u32 | ((x.rem_euclid(32) as u32) << 5 | y.rem_euclid(32) as u32) << 14 | index;
                    let row = serde_json::json!([id, x, y, mesh >> 30, shape.key, shape.casts(), shape.triangles, shape.vertices, shape.center, shape.radius]);
                    writeln!(out, "{row}").unwrap();
                    index += 1;
                }
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args[0] == "--census" {
        return census(&args[1..].iter().map(PathBuf::from).collect::<Vec<_>>());
    }
    if args[0] == "--materials" {
        return materials(&args[1..].iter().map(PathBuf::from).collect::<Vec<_>>());
    }
    if args[0] == "--listed" {
        let assets = AssetResolver::new(Vec::new(), &[PathBuf::from(&args[2])]).unwrap();
        return listed(&Plugin::open(Path::new(&args[1])).unwrap(), &assets, Path::new(&args[3]));
    }
    let plugin = Plugin::open(Path::new(&args[0])).unwrap();
    let world = u32::from_str_radix(&args[1], 16).unwrap();
    let (mut roots, mut loose, mut archive_paths, mut mode) = (Vec::new(), Vec::new(), Vec::new(), "");
    for arg in &args[2..] {
        match arg.as_str() {
            "--loose" | "--archive" => mode = arg,
            _ if mode == "--loose" => loose.push(PathBuf::from(arg)),
            _ if mode == "--archive" => archive_paths.push(PathBuf::from(arg)),
            _ => {
                let (x, y) = arg.split_once(',').unwrap();
                roots.push((x.parse().unwrap(), y.parse().unwrap()));
            }
        }
    }
    let assets = AssetResolver::new(loose, &archive_paths).unwrap();
    let mut rows = std::env::var_os("ROWS").map(|path| std::io::BufWriter::new(std::fs::File::create(path).unwrap()));
    for root in roots {
        if let Some(rows) = &mut rows {
            write_rows(&plugin, &assets, world, root, rows);
        }
        println!("{}", cluster(&plugin, &assets, world, root));
    }
}
