//! Previs scene for a CELL whose references are precombined: every group
//! shape contributes its geometry, from the PSG or carried in the NIF, expanded through the PCD transforms.

use nif_core_native::model::{NifBlock, NifFile, NifValue};
use rustc_hash::FxHashSet;

use crate::assets::AssetResolver;
use crate::error::{PrevisError, Result};
use crate::f32ops::{Transform, Vec3, add, dot, mul};
use crate::nif::{float, integer, matrix, shader_state, vec3};
use crate::shader::is_shadow_only;
use crate::scene::{
    Geometry, INSTANCE_TARGET, INSTANCE_TARGET_OCCLUDER, INSTANCE_UNLISTED, MODEL_ID_BASE, Scene, compact_geometry, instance,
    snapped_volume,
};

const POSITION_PRECISION_MASK: u64 = 0x0040_1000_0000_0000;

const SHARED_GEOMETRY: &str = "BSPackedCombinedSharedGeomDataExtra";
/// The form most mods' group NIFs use: the vertices and triangles are in the block, no CSG is involved.
const OWN_GEOMETRY: &str = "BSPackedCombinedGeomDataExtra";

pub(crate) fn uses_shared_geometry(nif: &NifFile) -> bool {
    nif.blocks.iter().any(|block| block.type_name == SHARED_GEOMETRY)
}

pub struct PsgEntry {
    pub vertex_desc: u64,
    pub vertex_count: usize,
    pub index_count: usize,
    pub data: Vec<u8>,
}

pub trait PsgSource {
    /// `None` when no row starts at `offset`.
    fn entry(&mut self, offset: u32) -> Result<Option<&PsgEntry>>;
}

fn positions(entry: &PsgEntry) -> Result<Vec<Vec3>> {
    let stride = ((entry.vertex_desc & 0xF) * 4) as usize;
    if stride == 0 {
        return Err(PrevisError::invalid("PSG vertex descriptor has a zero stride"));
    }
    let precision = entry.vertex_desc & POSITION_PRECISION_MASK;
    let full = precision == 0 || precision == POSITION_PRECISION_MASK;
    Ok((0..entry.vertex_count)
        .map(|index| {
            let base = index * stride;
            let d = &entry.data;
            if full {
                [0, 4, 8].map(|o| f32::from_le_bytes(d[base + o..base + o + 4].try_into().unwrap()))
            } else {
                [0, 2, 4].map(|o| half::f16::from_bits(u16::from_le_bytes([d[base + o], d[base + o + 1]])).to_f32())
            }
        })
        .collect())
}

fn indices(entry: &PsgEntry) -> Vec<u16> {
    let offset = entry.vertex_count * ((entry.vertex_desc & 0xF) * 4) as usize;
    (0..entry.index_count)
        .map(|i| u16::from_le_bytes([entry.data[offset + i * 2], entry.data[offset + i * 2 + 1]]))
        .collect()
}

fn own_geometry(data: &NifValue) -> Result<(Vec<Vec3>, Vec<u16>)> {
    let (NifValue::Bytes(vertices), NifValue::Bytes(triangles)) = (member(data, "Vertex Data")?, member(data, "Triangles")?) else {
        return Err(PrevisError::invalid("PCD geometry is missing"));
    };
    let descriptor = member_u64(data, "Vertex Desc")?;
    let vertex_count = member_u64(data, "Num Verts")? as usize;
    if vertices.len() != vertex_count * ((descriptor & 0xF) * 4) as usize {
        return Err(PrevisError::invalid("PCD geometry size is inconsistent"));
    }
    let indices = triangles.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
    Ok((crate::nif::decode_positions(descriptor, vertex_count, vertices)?, indices))
}

struct ShapePair {
    shape: usize,
    packed: usize,
    shader: usize,
}

fn shape_pairs(nif: &NifFile) -> Result<Vec<ShapePair>> {
    // An empty or garbage file parses as a NIF of no version with no blocks.
    if nif.blocks.is_empty() {
        return Err(PrevisError::invalid("group NIF has no blocks: its file is empty or damaged"));
    }
    let schema = &*nif_core_native::schema::SCHEMA;
    let mut visited = FxHashSet::default();
    let mut pairs = Vec::new();
    fn visit(
        nif: &NifFile,
        schema: &nif_core_native::schema::NifSchema,
        id: usize,
        visited: &mut FxHashSet<usize>,
        pairs: &mut Vec<ShapePair>,
    ) -> Result<()> {
        if !visited.insert(id) {
            return Ok(());
        }
        let block = &nif.blocks[id];
        let children: Vec<usize> = block
            .get_refs(schema)
            .into_iter()
            .filter(|&r| r >= 0 && (r as usize) < nif.blocks.len())
            .map(|r| r as usize)
            .collect();
        if matches!(block.type_name.as_str(), "BSTriShape" | "BSMeshLODTriShape") {
            let owned: Vec<usize> = children.into_iter().filter(|&c| visited.insert(c)).collect();
            let of = |name: &str| owned.iter().copied().filter(|&c| nif.blocks[c].type_name == name).collect::<Vec<_>>();
            let packed = [of(SHARED_GEOMETRY), of(OWN_GEOMETRY)].concat();
            let shaders: Vec<usize> = owned
                .iter()
                .copied()
                .filter(|&c| nif.blocks[c].type_name.ends_with("ShaderProperty"))
                .collect();
            if packed.len() != 1 || shaders.len() != 1 || of("NiAlphaProperty").len() > 1 {
                return Err(PrevisError::unsupported(format!(
                    "group shape {id} is outside the PCD + shader subset"
                )));
            }
            pairs.push(ShapePair {
                shape: id,
                packed: packed[0],
                shader: shaders[0],
            });
            return Ok(());
        }
        if block.type_name.ends_with("TriShape") {
            return Err(PrevisError::unsupported(format!("group shape {id} is a {}, which is not read", block.type_name)));
        }
        for child in children {
            visit(nif, schema, child, visited, pairs)?;
        }
        Ok(())
    }
    let roots: Vec<usize> = nif
        .header
        .footer_roots
        .iter()
        .filter(|&&r| r >= 0 && (r as usize) < nif.blocks.len())
        .map(|&r| r as usize)
        .collect();
    for root in if roots.is_empty() { vec![0] } else { roots } {
        visit(nif, schema, root, &mut visited, &mut pairs)?;
    }
    Ok(pairs)
}

fn structs(value: Option<&NifValue>) -> Result<&[NifValue]> {
    match value {
        Some(NifValue::Array(items)) => Ok(items),
        _ => Err(PrevisError::invalid("PCD table is missing")),
    }
}

fn member<'a>(value: &'a NifValue, name: &str) -> Result<&'a NifValue> {
    match value {
        NifValue::Struct(fields) => fields
            .get(name)
            .ok_or_else(|| PrevisError::invalid(format!("PCD entry has no {name}"))),
        _ => Err(PrevisError::invalid("PCD entry is not a struct")),
    }
}

fn member_u64(value: &NifValue, name: &str) -> Result<u64> {
    match member(value, name)? {
        NifValue::UInt(v) => Ok(*v),
        NifValue::Int(v) if *v >= 0 => Ok(*v as u64),
        _ => Err(PrevisError::invalid(format!("PCD {name} is not an integer"))),
    }
}

fn member_transform(value: &NifValue) -> Result<Transform> {
    let invalid = || PrevisError::invalid("PCD transform is malformed");
    Ok(Transform {
        rotation: matrix(member(value, "Rotation")?).ok_or_else(invalid)?,
        translation: vec3(member(value, "Translation")?).ok_or_else(invalid)?,
        scale: float(member(value, "Scale")?).ok_or_else(invalid)?,
    })
}

/// CK re-derives the shape origin from the PCD instance bounds in double
/// precision, rounding only the final centre.
fn shape_translation(object_data: &[NifValue]) -> Result<Vec3> {
    let mut bounds = Vec::new();
    for data in object_data {
        for combined in structs(Some(member(data, "Combined")?))? {
            let sphere = member(combined, "Bounding Sphere")?;
            let center = vec3(member(sphere, "Center")?).ok_or_else(|| PrevisError::invalid("PCD bound centre"))?;
            let radius = float(member(sphere, "Radius")?).ok_or_else(|| PrevisError::invalid("PCD bound radius"))?;
            bounds.push(([center[0] as f64, center[1] as f64, center[2] as f64], radius as f64));
        }
    }
    let (&(mut center, mut radius), rest) = bounds
        .split_first()
        .ok_or_else(|| PrevisError::invalid("PCD object has no combined instances"))?;
    for &(other_center, other_radius) in rest {
        let delta = [0, 1, 2].map(|a| other_center[a] - center[a]);
        let distance = (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();
        if radius >= distance + other_radius {
            continue;
        }
        if other_radius >= distance + radius {
            center = other_center;
            radius = other_radius;
            continue;
        }
        let merged = (distance + radius + other_radius) * 0.5;
        let fraction = (merged - radius) / distance;
        center = [0, 1, 2].map(|a| center[a] + fraction * delta[a]);
        radius = merged;
    }
    Ok(center.map(|v| v as f32))
}

fn apply_inverse(point: &Vec3, rotation: &[[f32; 3]; 3], translation: &Vec3, scale: f32) -> Vec3 {
    let delta = [0, 1, 2].map(|i| add(point[i], -translation[i]));
    let inverse_scale = (1.0f64 / scale as f64) as f32;
    [0, 1, 2].map(|i| mul(dot(&[rotation[0][i], rotation[1][i], rotation[2][i]], &delta), inverse_scale))
}

fn shape_geometry(
    shape: &NifBlock,
    packed: &NifBlock,
    psg: &mut dyn PsgSource,
    world: &mut Vec<Vec3>,
) -> Result<(Geometry, [f32; 12])> {
    let object_data = structs(packed.get_field("Object Data"))?;
    let objects = if packed.type_name == SHARED_GEOMETRY { Some(structs(packed.get_field("Object"))?) } else { None };
    if integer(packed, "Num Data")? as usize != object_data.len() || objects.is_some_and(|o| o.len() != object_data.len()) {
        return Err(PrevisError::invalid("PCD object tables have inconsistent lengths"));
    }
    let rotation = matrix(shape.get_field("Rotation").ok_or_else(|| PrevisError::invalid("shape rotation"))?)
        .ok_or_else(|| PrevisError::invalid("shape rotation"))?;
    let scale = float(shape.get_field("Scale").ok_or_else(|| PrevisError::invalid("shape scale"))?)
        .ok_or_else(|| PrevisError::invalid("shape scale"))?;
    if scale == 0.0 {
        return Err(PrevisError::invalid("combined shape has zero scale"));
    }
    let translation = shape_translation(object_data)?;
    let lod = shape.type_name == "BSMeshLODTriShape";
    let mut geometry = Geometry::default();
    for (index, data) in object_data.iter().enumerate().rev() {
        let (vertices, all) = match objects {
            Some(objects) => {
                let offset = member_u64(&objects[index], "Data Offset")? as u32;
                let entry = psg
                    .entry(offset)?
                    .ok_or_else(|| PrevisError::invalid(format!("PCD references missing PSG offset {offset}")))?;
                if member_u64(data, "Vertex Desc")? != entry.vertex_desc || member_u64(data, "Num Verts")? as usize != entry.vertex_count {
                    return Err(PrevisError::invalid("PCD object metadata does not match its PSG entry"));
                }
                (positions(entry)?, indices(entry))
            }
            None => own_geometry(data)?,
        };
        let (first, count) = if lod {
            (0, all.len())
        } else {
            (member_u64(data, "Tri Offset LOD0")? as usize, member_u64(data, "Tri Count LOD0")? as usize * 3)
        };
        let range = all
            .get(first..first + count)
            .filter(|r| r.iter().all(|&i| (i as usize) < vertices.len()))
            .ok_or_else(|| PrevisError::invalid("PCD LOD0 index range is invalid"))?;
        let (compact, remapped) = compact_geometry(&vertices, range);
        for combined in structs(Some(member(data, "Combined")?))? {
            let transform = member_transform(member(combined, "Transform")?)?;
            let base = geometry.vertices.len() as u32;
            for point in &compact {
                let placed = transform.apply(point);
                world.push(placed);
                geometry.vertices.push(apply_inverse(&placed, &rotation, &translation, scale));
            }
            geometry
                .triangles
                .extend(remapped.chunks_exact(3).map(|t| [base + t[0], base + t[1], base + t[2]]));
        }
    }
    if geometry.vertices.len() > integer(packed, "Num Vertices")? as usize {
        return Err(PrevisError::invalid("compacted vertex count exceeds the shape vertex count"));
    }
    if geometry.triangles.len() != integer(packed, "Num Triangles")? as usize {
        return Err(PrevisError::invalid("PCD combined triangle count does not match the shape"));
    }
    let matrix = [
        rotation[0][0], rotation[0][1], rotation[0][2], translation[0],
        rotation[1][0], rotation[1][1], rotation[1][2], translation[1],
        rotation[2][0], rotation[2][1], rotation[2][2], translation[2],
    ];
    Ok((geometry, matrix))
}

pub type CombinedRow = (Geometry, [f32; 12], u32);

pub fn no_combined_geometry() -> PrevisError {
    PrevisError::invalid("no supported combined geometry found")
}

/// The group shapes of one group NIF in hierarchy preorder, each passed to `emit` with the world-space vertices
/// it places. Counted across a CELL's groups in XCRI mesh-ID order, the running shape index is the index in
/// CK's combined object IDs.
pub fn group_rows(
    nif: &NifFile,
    psg: &mut dyn PsgSource,
    assets: &AssetResolver,
    emit: &mut dyn FnMut(CombinedRow, &[Vec3]),
) -> Result<()> {
    let mut world = Vec::new();
    for pair in shape_pairs(nif)? {
        world.clear();
        let (geometry, transform) = shape_geometry(&nif.blocks[pair.shape], &nif.blocks[pair.packed], psg, &mut world)?;
        let shader = &nif.blocks[pair.shader];
        let (non_occluder, zbuffer_write) = shader_state(Some(shader), assets)?;
        let lighting = shader.type_name == "BSLightingShaderProperty";
        let occludes = !non_occluder && (!lighting || zbuffer_write);
        let flags = if lighting && is_shadow_only(shader) {
            INSTANCE_TARGET | INSTANCE_UNLISTED
        } else if occludes {
            INSTANCE_TARGET_OCCLUDER
        } else {
            INSTANCE_TARGET
        };
        emit((geometry, transform, flags), &world);
    }
    Ok(())
}

pub fn combined_scene(psg: &mut dyn PsgSource, groups: &[NifFile], assets: &AssetResolver) -> Result<Scene> {
    let mut scene = Scene::default();
    let mut world = Vec::new();
    for nif in groups {
        group_rows(nif, psg, assets, &mut |(geometry, transform, flags), placed| {
            let index = scene.instances.len() as u32;
            scene.instances.push(instance(MODEL_ID_BASE + index, index, transform, flags, &geometry));
            scene.geometries.push(geometry);
            world.extend_from_slice(placed);
        })?;
    }
    if scene.instances.is_empty() || world.is_empty() {
        return Err(no_combined_geometry());
    }
    scene.volumes.push(snapped_volume(&world));
    Ok(scene)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use indexmap::IndexMap;
    use nif_core_native::model::NifFile;

    fn fields(entries: Vec<(&str, NifValue)>) -> IndexMap<String, NifValue> {
        entries.into_iter().map(|(name, value)| (name.to_string(), value)).collect()
    }

    /// A group NIF with one shape that carries its own geometry: the 512-unit triangle placed at X 0 and X 1000.
    pub(crate) fn own_geometry_nif() -> Vec<u8> {
        let f = |v: f32| NifValue::Float(v as f64);
        let u = NifValue::UInt;
        let vector = |v: [f32; 3]| NifValue::Struct(fields(vec![("x", f(v[0])), ("y", f(v[1])), ("z", f(v[2]))]));
        let sphere = |center, radius| NifValue::Struct(fields(vec![("Center", vector(center)), ("Radius", f(radius))]));
        let identity = || NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);
        let combined = |x: f32| {
            let transform = NifValue::Struct(fields(vec![("Rotation", identity()), ("Translation", vector([x, 0.0, 0.0])), ("Scale", f(1.0))]));
            NifValue::Struct(fields(vec![("Grayscale to Palette Scale", f(1.0)), ("Transform", transform), ("Bounding Sphere", sphere([x, 0.0, 0.0], 512.0))]))
        };
        let vertex = |v: [f32; 3]| NifValue::Struct(fields(vec![("Vertex", vector(v))]));
        let triangle = NifValue::Struct(fields(vec![("v1", u(0)), ("v2", u(1)), ("v3", u(2))]));
        let descriptor = 0x0040_1000_0000_0004;
        let object = NifValue::Struct(fields(vec![
            ("Num Verts", u(3)), ("LOD Levels", u(3)),
            ("Tri Count LOD0", u(1)), ("Tri Offset LOD0", u(0)),
            ("Tri Count LOD1", u(0)), ("Tri Offset LOD1", u(0)),
            ("Tri Count LOD2", u(0)), ("Tri Offset LOD2", u(0)),
            ("Num Combined", u(2)), ("Combined", NifValue::Array(vec![combined(0.0), combined(1000.0)])),
            ("Vertex Desc", u(descriptor)),
            ("Vertex Data", NifValue::Array(vec![vertex([0.0; 3]), vertex([0.0, 512.0, 0.0]), vertex([0.0, 0.0, 512.0])])),
            ("Triangles", NifValue::Array(vec![triangle])),
        ]));
        let mut nif = NifFile::new("fo4");
        let shape = nif.add_block("BSTriShape", None);
        let packed = nif.add_block(OWN_GEOMETRY, None);
        let shader = nif.add_block("BSLightingShaderProperty", None);
        for (block, values) in [
            (0, vec![("Num Children", u(1)), ("Children", NifValue::Array(vec![NifValue::Ref(shape as i32)]))]),
            (shape, vec![
                ("Num Extra Data List", u(1)), ("Extra Data List", NifValue::Array(vec![NifValue::Ref(packed as i32)])),
                ("Rotation", identity()), ("Translation", vector([500.0, 0.0, 0.0])), ("Scale", f(1.0)),
                ("Shader Property", NifValue::Ref(shader as i32)), ("Bounding Sphere", sphere([0.0; 3], 1012.0)),
            ]),
            (packed, vec![
                ("Name", NifValue::String("PCD".into())), ("Vertex Desc", u(descriptor)), ("Num Vertices", u(6)), ("Num Triangles", u(2)),
                ("Num Data", u(1)), ("Object Data", NifValue::Array(vec![object])),
            ]),
            (shader, vec![("Shader Flags 2", u(1))]),
        ] {
            for (name, value) in values {
                nif.blocks[block].set_field(name, value);
            }
        }
        nif.to_bytes().unwrap()
    }

    #[test]
    fn a_group_that_carries_its_own_geometry_needs_no_csg() {
        struct NoCsg;
        impl PsgSource for NoCsg {
            fn entry(&mut self, _: u32) -> Result<Option<&PsgEntry>> {
                panic!("no CSG is needed");
            }
        }
        let mut nif = NifFile::from_bytes_raw_arrays(&own_geometry_nif(), None).unwrap();
        assert!(!uses_shared_geometry(&nif));
        let assets = AssetResolver::new(Vec::new(), &[]).unwrap();
        let mut rows = Vec::new();
        group_rows(&nif, &mut NoCsg, &assets, &mut |row, world| rows.push((row.2, row.0.triangles.len(), world.to_vec()))).unwrap();
        let world = vec![[0.0, 0.0, 0.0], [0.0, 512.0, 0.0], [0.0, 0.0, 512.0], [1000.0, 0.0, 0.0], [1000.0, 512.0, 0.0], [1000.0, 0.0, 512.0]];
        assert_eq!(rows, [(INSTANCE_TARGET_OCCLUDER, 2, world.clone())]);

        let shader = nif.blocks.iter_mut().find(|b| b.type_name == "BSLightingShaderProperty").unwrap();
        for (name, flags) in [("Shader Flags 1", 0x8010_0200), ("Shader Flags 2", 0x0004_0081)] {
            crate::shader::set_bare(&mut shader.fields, name, NifValue::UInt(flags));
        }
        rows.clear();
        group_rows(&nif, &mut NoCsg, &assets, &mut |row, world| rows.push((row.2, row.0.triangles.len(), world.to_vec()))).unwrap();
        assert_eq!(rows, [(INSTANCE_TARGET | INSTANCE_UNLISTED, 2, world)], "a shadow-only shape hides nothing and is listed nowhere");
    }
}
