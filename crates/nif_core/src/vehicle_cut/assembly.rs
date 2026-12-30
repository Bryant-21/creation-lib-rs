//! A vehicle the game itself puts together from modules (a Starfield ship: some thirty meshes, a thousand shapes, a million
//! triangles). Each module is thinned once ([`thin`]), for every ship
//! that has it, then the shapes of a ship that share a part and a material become one.

use super::*;

const VF_FULL_PRECISION: u64 = 0x400 << 44;
/// A full-precision position is two words longer than a half one.
const FULL_PRECISION_WORDS: u64 = 2;
const MAX_VERTICES: usize = u16::MAX as usize;
const BODY: &str = "Body";
/// NiAVObject flags: bit 0 hides it, 14 is a plain node's.
const HIDDEN: u64 = 1;
const SHOWN: i64 = 14;

/// `ratio` and `max_error` (game units) are how far each module is thinned (the `decimate` processor's). `skip` leaves out
/// every shape whose name or material has one of its words, unless a part asks for the shape by a word. `parts` are the nodes the extras' own `parts` name, at
/// their pivots, `folded` how far some of them (a quaternion, x y z w) are turned on them while the ship is parked, and `hidden` those the
/// plugin shows (an engine's flames). `hull` is the chassis, one convex piece a box: a hull fitted to shapes merged across the ship would fill it in.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assembly {
    pub ratio: f64,
    pub max_error: f64,
    #[serde(default)]
    pub skip: Vec<String>,
    #[serde(default)]
    pub parts: IndexMap<String, [f64; 3]>,
    #[serde(default)]
    pub folded: IndexMap<String, [f64; 4]>,
    #[serde(default)]
    pub hidden: Vec<String>,
    pub hull: Vec<[f64; 6]>,
}

/// A converted module, thinned and with its shapes where they show: what `cut` takes for a spec with an `assembly`.
pub fn thin(module: &[u8], ratio: f64, max_error: f64) -> Result<Vec<u8>, String> {
    let mut nif = load(module)?;
    unskin(&mut nif)?;
    // Landing gear and ramps hang under animated nodes, which a plain bake leaves where they are.
    crate::processors::apply_transforms(&mut nif, &json!({"apply_animated": true, "apply_collision": true, "apply_controller_manager": true}));
    crate::processors::convert_block_types(&mut nif, &json!({"from": "BSMeshLODTriShape", "to": "BSTriShape"}))?;
    for id in shapes(&nif) {
        full_precision(&mut nif.blocks[id]);
    }
    // The transforms the pass above leaves on the nodes; `join` reads a shape's own only.
    bake(&mut nif);
    crate::processors::decimate(&mut nif, &json!({"ratio": ratio, "max_error": max_error}))?;
    to_bytes(&mut nif)
}

/// Half floats are a unit apart 1024 units out, which is well inside a ship.
fn full_precision(block: &mut NifBlock) {
    let desc = block.get_field("Vertex Desc").map_or(0, NifValue::as_i64) as u64;
    if desc & VF_FULL_PRECISION != 0 {
        return;
    }
    let (vertices, faces) = (block.vertex_data().len(), triangles(block).len());
    let bytes = vertex_bytes(block, vertices, faces);
    // Nibbles 2 to 9 are the other attributes' offsets in words, 0 for one the vertex has not.
    let moved = (2..10).filter(|nibble| desc >> (4 * nibble) & 0xF != 0).fold(desc, |desc, nibble| desc + (FULL_PRECISION_WORDS << (4 * nibble)));
    block.original_bytes = None;
    block.set_field("Vertex Desc", NifValue::UInt((moved + FULL_PRECISION_WORDS) | VF_FULL_PRECISION));
    block.set_field("Data Size", NifValue::UInt(((bytes + 4 * FULL_PRECISION_WORDS as usize) * vertices + 6 * faces) as u64));
}

/// One shape of the ship: its geometry in the file's own bytes, a hundredth of what it takes as values.
struct Joined {
    block: usize,
    vertices: Vec<u8>,
    triangles: Vec<u8>,
}

/// The ship from its modules' [`thin`] bytes: each placed, its skipped shapes left out, and the shapes that share a part and a material
/// joined, a new one started where the 16-bit vertex indices run out.
pub(super) fn join(source: &[u8], extras: &[Vec<u8>], spec: &Spec, plan: &Assembly) -> Result<Cut, String> {
    if extras.len() != spec.extra.len() {
        return Err(format!("{} extra model(s) for {} `extra` entries", extras.len(), spec.extra.len()));
    }
    if spec.yaw != 0.0 || spec.roll != 0.0 || spec.scale.is_some() {
        return Err("an assembly's modules are placed as the ship stands: it takes no yaw, roll or scale".to_string());
    }
    let shift = [spec.shift[0], spec.shift[1], spec.raise];
    let mut nif = serialized(source)?;
    let root = *tree(&nif).roots.first().ok_or("no root")?;
    let mut groups: IndexMap<(String, String, u64), Vec<Joined>> = IndexMap::new();
    let modules = std::iter::once((source, None)).chain(extras.iter().map(Vec::as_slice).zip(spec.extra.iter().map(Extra::placed)));
    for (bytes, placed) in modules {
        let mut module = serialized(bytes)?;
        let words = placed.map(|placed| &placed.parts);
        let turn = placed.map_or([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]], PlacedExtra::rotation);
        let scale = placed.and_then(|placed| placed.scale).unwrap_or(1.0);
        let at = placed.and_then(|placed| placed.at).unwrap_or_default();
        for id in shapes(&module) {
            let (own, material) = (name(&module.blocks[id]).to_ascii_lowercase(), material(&module, id).to_ascii_lowercase());
            let has = |words: &[String]| words.iter().map(|word| word.to_ascii_lowercase()).any(|word| own.contains(&word) || material.contains(&word));
            let taken = words.and_then(|parts| parts.iter().find(|(_, words)| has(words)));
            // An empty word takes a whole module, but not the thruster flame hidden in it.
            if has(&plan.skip) && taken.is_none_or(|(_, words)| words.iter().any(String::is_empty)) {
                continue;
            }
            let part = taken.map_or(BODY, |(part, _)| part.as_str());
            let pivot = plan.parts.get(part).copied().unwrap_or_default();
            let block = &mut module.blocks[id];
            let desc = block.get_field("Vertex Desc").map_or(0, NifValue::as_i64) as u64;
            let own_at = vec3(block.get_field("Translation")).unwrap_or_default();
            let (Some((vertices, layout)), Some(faces)) = (block.raw_vertex_data(), block.raw_triangles()) else {
                return Err(format!("{own}: no packed geometry"));
            };
            if block.type_name != "BSTriShape" || desc & VF_FULL_PRECISION == 0 {
                return Err(format!("{own}: a {} that `thin` did not make", block.type_name));
            }
            let (stride, mut vertices, faces) = (layout.stride(), vertices.to_vec(), faces.to_vec());
            let place = |p: [f64; 3]| {
                let p = [0, 1, 2].map(|k| scale * (p[k] + own_at[k]));
                [0, 1, 2].map(|k| turn[k][0] * p[0] + turn[k][1] * p[1] + turn[k][2] * p[2] + at[k] + shift[k] - pivot[k])
            };
            vertices.chunks_exact_mut(stride).for_each(|vertex| place_vertex(vertex, desc, &turn, place));
            let empty = NifValue::Bytes(Vec::new());
            block.set_field("Vertex Data", empty.clone());
            block.set_field("Triangles", empty);
            block.set_field("Translation", xyz([0.0; 3]));
            let joined = groups.entry((part.to_string(), material, desc)).or_default();
            if joined.last().is_none_or(|last| (last.vertices.len() + vertices.len()) / stride > MAX_VERTICES) {
                let block = copy_blocks(&module, &[id], &mut nif, None)[&id];
                joined.push(Joined { block, vertices: Vec::new(), triangles: Vec::new() });
            }
            let last = joined.last_mut().expect("pushed above");
            let base = (last.vertices.len() / stride) as u16;
            last.vertices.append(&mut vertices);
            last.triangles.extend(faces.chunks_exact(2).flat_map(|i| (u16::from_le_bytes([i[0], i[1]]) + base).to_le_bytes()));
        }
    }

    let listed = tree(&nif);
    let mut doomed = shapes(&nif);
    mark_removed(&nif, &listed, root, false, &spec.remove, &mut doomed);
    doomed.sort_unstable();
    doomed.dedup();
    for block in &mut nif.blocks {
        let list = children(block);
        let kept: Vec<i32> = list.iter().copied().filter(|&child| !doomed.contains(&(child as usize))).collect();
        if kept.len() < list.len() {
            set_children(block, kept);
        }
    }
    for (part, &at) in &plan.parts {
        let (node, _) = add_node(&mut nif, part, at, (root, [0.0; 3]));
        if let Some(&[x, y, z, w]) = plan.folded.get(part) {
            let turn = [
                [1.0 - 2.0 * (y * y + z * z), 2.0 * (x * y - z * w), 2.0 * (x * z + y * w)],
                [2.0 * (x * y + z * w), 1.0 - 2.0 * (x * x + z * z), 2.0 * (y * z - x * w)],
                [2.0 * (x * z - y * w), 2.0 * (y * z + x * w), 1.0 - 2.0 * (x * x + y * y)],
            ];
            nif.blocks[node].set_field("Rotation", NifValue::Matrix33(turn.map(|row| row.map(|v| v as f32))));
        }
        if plan.hidden.contains(part) {
            let flags = nif.blocks[node].get_field("Flags").map_or(SHOWN, NifValue::as_i64) as u64;
            nif.blocks[node].set_field("Flags", NifValue::UInt(flags | HIDDEN));
        }
    }
    let mut held: IndexMap<String, (Vec<i32>, usize)> = IndexMap::new();
    for ((part, ..), joined) in groups {
        let (list, triangles) = held.entry(part.clone()).or_default();
        for shape in joined {
            *triangles += shape.triangles.len() / 6;
            fill(&mut nif.blocks[shape.block], format!("{part}:{}", list.len()), shape.vertices, shape.triangles);
            list.push(shape.block as i32);
        }
    }
    let nodes = name_ids(&nif);
    let mut report = Vec::new();
    for part in plan.parts.keys() {
        let (list, triangles) = held.shift_remove(part).ok_or_else(|| format!("{part}: no shape goes to it"))?;
        set_children(&mut nif.blocks[nodes[part]], list);
        report.push((part.clone(), triangles));
    }
    let body = held.into_values().flat_map(|(list, _)| list);
    let under = children(&nif.blocks[root]).into_iter().chain(body).collect();
    set_children(&mut nif.blocks[root], under);
    for (name, node) in &spec.nodes {
        add_node(&mut nif, name, node.at, (root, [0.0; 3]));
    }
    let bsx = *nodes.get("BSX").ok_or("no BSX block")?;
    nif.blocks[bsx].set_field("Integer Data", NifValue::UInt(BSX_FLAGS));
    remove(&mut nif, &doomed);
    // What only the source's own shapes used: their shaders and textures.
    let listed: HashSet<usize> = tree(&nif).order.into_iter().collect();
    let orphans: Vec<usize> = (0..nif.blocks.len()).filter(|id| !listed.contains(id)).collect();
    remove(&mut nif, &orphans);
    let root = *tree(&nif).roots.first().ok_or("no root")?;
    box_bodies(&mut nif, root, BODY, [0.0; 3], &plan.hull)?;
    Ok(Cut { bytes: to_bytes(&mut nif)?, parts: report })
}

fn serialized(bytes: &[u8]) -> Result<NifFile, String> {
    NifFile::from_bytes_serialized_geometry(bytes, None).map_err(|error| error.to_string())
}

/// Moves a full-precision vertex by `place` and turns its normal and tangents.
fn place_vertex(vertex: &mut [u8], desc: u64, turn: &[[f64; 3]; 3], place: impl Fn([f64; 3]) -> [f64; 3]) {
    let float = |vertex: &[u8], k: usize| f64::from(f32::from_le_bytes([vertex[4 * k], vertex[4 * k + 1], vertex[4 * k + 2], vertex[4 * k + 3]]));
    let position = place([0, 1, 2].map(|k| float(vertex, k)));
    for (k, v) in position.into_iter().enumerate() {
        vertex[4 * k..4 * k + 4].copy_from_slice(&(v as f32).to_le_bytes());
    }
    let turned = |v: [f64; 3]| [0, 1, 2].map(|k| (turn[k][0] * v[0] + turn[k][1] * v[1] + turn[k][2] * v[2]).clamp(-1.0, 1.0));
    let unpack = |byte: u8| f64::from(byte) / 127.5 - 1.0;
    let pack = |v: f64| ((v + 1.0) * 127.5).round() as u8;
    let offset = |nibble: u64| (desc >> (4 * nibble) & 0xF) as usize * 4;
    let (normal, tangent) = (offset(4), offset(5));
    for at in [normal, tangent].into_iter().filter(|&at| at != 0) {
        let v = turned([0, 1, 2].map(|k| unpack(vertex[at + k])));
        (0..3).for_each(|k| vertex[at + k] = pack(v[k]));
    }
    if normal != 0 && tangent != 0 {
        // The bitangent is spread over the position's, the normal's and the tangent's fourth components.
        let [x, y, z] = turned([float(vertex, 3), unpack(vertex[normal + 3]), unpack(vertex[tangent + 3])]);
        vertex[12..16].copy_from_slice(&(x as f32).to_le_bytes());
        vertex[normal + 3] = pack(y);
        vertex[tangent + 3] = pack(z);
    }
}

fn fill(block: &mut NifBlock, name: String, vertices: Vec<u8>, triangles: Vec<u8>) {
    let stride = block.raw_vertex_layout.expect("a module is read serialized").stride();
    let float = |bytes: &[u8]| f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let points: Vec<[f32; 3]> = vertices.chunks_exact(stride).map(|vertex| [0, 4, 8].map(|k| float(&vertex[k..]))).collect();
    block.original_bytes = None;
    block.set_field("Name", NifValue::String(name));
    block.set_field("Bounding Sphere", crate::processors::bounding_sphere(&points));
    block.set_field("Num Vertices", NifValue::UInt((vertices.len() / stride) as u64));
    block.set_field("Num Triangles", NifValue::UInt((triangles.len() / 6) as u64));
    block.set_field("Data Size", NifValue::UInt((vertices.len() + triangles.len()) as u64));
    block.set_field("Vertex Data", NifValue::Bytes(vertices));
    block.set_field("Triangles", NifValue::Bytes(triangles));
}

fn shapes(nif: &NifFile) -> Vec<usize> {
    tree(nif).order.into_iter().filter(|&id| nif.blocks[id].type_name.ends_with("TriShape")).collect()
}

fn shader(nif: &NifFile, shape: usize) -> Option<usize> {
    match nif.blocks[shape].get_field("Shader Property") {
        Some(&NifValue::Ref(id)) => usize::try_from(id).ok().filter(|&id| id < nif.blocks.len()),
        _ => None,
    }
}

fn material(nif: &NifFile, shape: usize) -> String {
    shader(nif, shape).map_or(String::new(), |shader| name(&nif.blocks[shader]).to_string())
}
