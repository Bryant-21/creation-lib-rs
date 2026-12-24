//! FO4 -> Starfield `BSGeometry` NIF + `.mesh` writer.
//!
//! nif_core parses and writes Starfield NIFs generically, so this module is the `.mesh` write path plus block
//! assembly. It does not use the `crate::sf_mesh` reader, which gets three constants wrong for writing: position
//! dequant asymmetry, the DEC3N `/511.5` basis and triangle winding.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use indexmap::IndexMap;

use crate::fo76_collision::HAVOK_SCALE;
use crate::model::{NifBlock, NifFile, NifHeader, NifValue};
use crate::sf_bone_map::SfHumanRig;
use crate::skeleton_repose::{BindMatrix, set_local};
use crate::starfield_collision::{self, CollisionPrim};

/// FO4 units -> Starfield metres, applied exactly once to every vertex position and node translation.
const FO4_TO_SF_SPATIAL: f32 = 1.0 / HAVOK_SCALE;

/// `.mesh` index buffer is `u16`: a single `BSGeometry`/`.mesh` pair cannot exceed this many vertices.
const MAX_MESH_VERTS: usize = 65535;

/// Starts the error for a FO4 NIF with nothing to write (no shape with vertex data, collision, light or connect
/// point); [`no_geometry_class`] follows in parentheses. Not a failure: callers write [`empty_starfield_nif`] or,
/// for distant LOD, nothing.
pub const NO_RENDER_GEOMETRY: &str = "starfield_write: no render geometry";

/// A Starfield NIF holding only a root node: the stand-in for a FO4 NIF with nothing Starfield draws from a NIF
/// (particle systems are `.psfx` there), so the records naming it still find a file.
pub fn empty_starfield_nif(root_name: &str) -> Result<Vec<u8>, String> {
    let mut nif = NifFile { header: new_starfield_header(), ..NifFile::default() };
    let root = nif.add_block("NiNode", None);
    let mut bsx = IndexMap::new();
    bsx.insert("Name".to_string(), NifValue::String("BSX".to_string()));
    bsx.insert("Integer Data".to_string(), NifValue::UInt(0));
    let bsx = nif.add_block("BSXFlags", Some(bsx));
    let block = &mut nif.blocks[root];
    block.set_field("Name", NifValue::String(root_name.to_string()));
    block.set_field("Flags", NifValue::UInt(14));
    block.set_field("Collision Object", NifValue::Ref(-1));
    block.set_field("Num Extra Data List", NifValue::UInt(1));
    block.set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(bsx as i32)]));
    block.set_field("Num Children", NifValue::UInt(0));
    block.set_field("Children", NifValue::Array(Vec::new()));
    nif.header.footer_roots = vec![root as i32];
    nif.to_bytes().map_err(|error| format!("starfield_write: failed to serialize output NIF: {error}"))
}

fn no_render_geometry(nif: &NifFile) -> String {
    // The lenient reader turns a non-NIF into zero blocks: that is a broken input, not a marker.
    if nif.blocks.is_empty() {
        return "starfield_write: input NIF has no blocks".to_string();
    }
    format!("{NO_RENDER_GEOMETRY} ({})", no_geometry_class(nif))
}

/// What a FO4 NIF without render geometry is: `particle/effect`, `camera`, `light`, or `marker/empty` (bare nodes,
/// connect points, animation controllers).
pub fn no_geometry_class(nif: &NifFile) -> &'static str {
    let any = |pred: fn(&str) -> bool| nif.blocks.iter().any(|block| pred(&block.type_name));
    if any(|t| t.contains("Particle") || t.starts_with("NiPSys") || t.starts_with("BSPSys") || matches!(t, "BSTriShape" | "BSSubIndexTriShape" | "BSMeshLODTriShape")) {
        "particle/effect"
    } else if any(|t| t == "NiCamera") {
        "camera"
    } else if any(|t| t.starts_with("Ni") && t.ends_with("Light")) {
        "light"
    } else {
        "marker/empty"
    }
}

pub struct StarfieldMeshOut {
    pub nif_bytes: Vec<u8>,
    /// `(relative path under Data, e.g. "geometries/<20hex>/<20hex>.mesh", bytes)`.
    pub mesh_files: Vec<(String, Vec<u8>)>,
    pub collision_fallback: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollisionMode {
    /// Extracts FO4 `bhkPhysicsSystem` collision and re-emits it for Starfield, falling back to a render-geometry AABB
    /// when a blob exists but does not decode.
    FromFo4Prims,
    /// Skip FO4 collision extraction; emit a single box hull over the converted render geometry.
    AabbFallback,
    None,
}

/// Converts a single FO4 NIF's static geometry (and optionally its collision) into a Starfield `BSGeometry` NIF plus
/// the `.mesh` files it references. `mat_path_for` maps a source FO4 shape (`BSTriShape`/`BSSubIndexTriShape` block)
/// to the output `.mat` path, e.g. `"materials/foo/bar.mat"` (forward slashes).
pub fn convert_fo4_nif_to_starfield(
    fo4_nif_bytes: &[u8],
    mat_path_for: &dyn Fn(&NifBlock) -> String,
    collision: CollisionMode,
) -> Result<StarfieldMeshOut, String> {
    let nif_in = NifFile::from_bytes(fo4_nif_bytes, None)
        .map_err(|error| format!("starfield_write: failed to parse FO4 NIF: {error}"))?;
    convert_fo4_nif_to_starfield_parsed(&nif_in, mat_path_for, collision, None)
}

/// `skin_rig`: FO4 skinned shapes are rebound onto the Starfield human rig (`crate::sf_bone_map`) or skinned onto a
/// creature's own rig (`SfHumanRig::creature`); without it they are written as statics.
pub fn convert_fo4_nif_to_starfield_parsed(
    nif_in: &NifFile,
    mat_path_for: &dyn Fn(&NifBlock) -> String,
    collision: CollisionMode,
    skin_rig: Option<&SfHumanRig>,
) -> Result<StarfieldMeshOut, String> {
    convert_parsed(nif_in, mat_path_for, collision, skin_rig, 1.0, true)
}

/// A distant-LOD level: static geometry only, no collision, each shape simplified to about `triangle_ratio` of its
/// triangles.
pub fn convert_fo4_nif_to_starfield_lod(
    nif_in: &NifFile,
    mat_path_for: &dyn Fn(&NifBlock) -> String,
    triangle_ratio: f32,
) -> Result<StarfieldMeshOut, String> {
    convert_parsed(nif_in, mat_path_for, CollisionMode::None, None, triangle_ratio, false)
}

fn convert_parsed(
    nif_in: &NifFile,
    mat_path_for: &dyn Fn(&NifBlock) -> String,
    collision: CollisionMode,
    skin_rig: Option<&SfHumanRig>,
    triangle_ratio: f32,
    // Lights and connect points: the full model only, never a distant-LOD level.
    attachments: bool,
) -> Result<StarfieldMeshOut, String> {
    let lights: Vec<usize> = if attachments { (0..nif_in.blocks.len()).filter(|&id| nif_in.blocks[id].type_name == "NiPointLight").collect() } else { Vec::new() };
    let (parent_points, child_points) =
        if attachments { (crate::weapon_assembly::parent_points(nif_in), crate::weapon_assembly::child_points(nif_in)) } else { Default::default() };
    let mut extracted: Vec<ExtractedShape> =
        nif_in.blocks.iter().filter_map(extract_shape).collect();
    if let Some(rig) = skin_rig {
        for shape in &mut extracted {
            rebind_shape(rig, nif_in, shape)?;
        }
    }
    if triangle_ratio < 1.0 {
        extracted = extracted.into_iter().map(|shape| decimate_shape(shape, triangle_ratio)).collect();
    }
    // A collision-only FO4 NIF (invisible wall, blocker), a light attachment or a connect-point
    // dummy (PA lamp, weapon receiver) keeps what it has; with none of them there is nothing to write.
    if extracted.is_empty()
        && lights.is_empty()
        && parent_points.is_empty()
        && child_points.is_empty()
        && (collision != CollisionMode::FromFo4Prims || starfield_collision::extract_fo4_collision_prims_from_nif(nif_in)?.is_empty())
    {
        return Err(no_render_geometry(nif_in));
    }

    let expanded: Vec<ExtractedShape> = extracted
        .into_iter()
        .flat_map(|shape| split_oversized(shape, MAX_MESH_VERTS))
        .collect();

    let mut nif_out = NifFile {
        header: new_starfield_header(),
        ..NifFile::default()
    };

    let root_name = nif_in
        .blocks
        .iter()
        .find(|block| matches!(block.type_name.as_str(), "NiNode" | "BSFadeNode"))
        .and_then(|block| string_field(block, "Name"))
        .unwrap_or_default();
    let root_id = nif_out.add_block("NiNode", None);
    nif_out.blocks[root_id].set_field("Name", NifValue::String(root_name));
    nif_out.blocks[root_id].set_field("Flags", NifValue::UInt(14));
    nif_out.blocks[root_id].set_field("Collision Object", NifValue::Ref(-1));

    let mut mesh_files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut children: Vec<NifValue> = Vec::new();

    for (index, shape) in expanded.iter().enumerate() {
        let geo_id = emit_shape(&mut nif_out, shape, index, mat_path_for, root_id, &mut mesh_files);
        children.push(NifValue::Ref(geo_id as i32));
    }
    for &id in &lights {
        children.push(NifValue::Ref(emit_point_light(&mut nif_out, nif_in, id) as i32));
    }

    let mut collision_fallback = false;
    let collision_out = match collision {
        CollisionMode::None => None,
        CollisionMode::FromFo4Prims => {
            let prims = starfield_collision::extract_fo4_collision_prims_from_nif(nif_in)?;
            collision_fallback = !prims.is_empty()
                && prims.iter().all(|prim| matches!(prim, CollisionPrim::Box { .. }));
            match starfield_collision::emit_starfield_collision(&prims) {
                Ok(out) => out,
                // Flat FO4 collision (coplanar hull) gets the render-mesh box instead.
                Err(error) if expanded.is_empty() => return Err(error),
                Err(_) => {
                    collision_fallback = true;
                    let prim = aabb_collision_prim(&expanded);
                    starfield_collision::emit_starfield_collision(std::slice::from_ref(&prim))?
                }
            }
        }
        CollisionMode::AabbFallback => {
            collision_fallback = true;
            let prim = aabb_collision_prim(&expanded);
            starfield_collision::emit_starfield_collision(std::slice::from_ref(&prim))?
        }
    };

    let mut bsx_flags: u64 = 0;
    if let Some(out) = collision_out {
        let phys_id = nif_out.add_block("bhkPhysicsSystem", None);
        nif_out.blocks[phys_id].set_field(
            "Binary Data",
            crate::cloth::bytes_to_byte_array(&out.physics_system_binary_data),
        );

        let mut co_fields = IndexMap::new();
        co_fields.insert("Target".to_string(), NifValue::Ref(root_id as i32));
        co_fields.insert(
            "Flags".to_string(),
            NifValue::UInt(out.collision_object_flags as u64),
        );
        co_fields.insert("Data".to_string(), NifValue::Ref(phys_id as i32));
        co_fields.insert("Body ID".to_string(), NifValue::UInt(out.body_id as u64));
        let co_id = nif_out.add_block("bhkNPCollisionObject", Some(co_fields));

        nif_out.blocks[root_id].set_field("Collision Object", NifValue::Ref(co_id as i32));
        bsx_flags |= out.bsx_flags_value;
    }

    let mut bsx_fields = IndexMap::new();
    bsx_fields.insert("Name".to_string(), NifValue::String("BSX".to_string()));
    bsx_fields.insert("Integer Data".to_string(), NifValue::UInt(bsx_flags));
    let bsx_id = nif_out.add_block("BSXFlags", Some(bsx_fields));
    let mut extra = vec![NifValue::Ref(bsx_id as i32)];
    extra.extend(emit_root_connect_points(&mut nif_out, nif_in, &parent_points, child_points));

    nif_out.blocks[root_id].set_field("Num Extra Data List", NifValue::UInt(extra.len() as u64));
    nif_out.blocks[root_id].set_field("Extra Data List", NifValue::Array(extra));
    nif_out.blocks[root_id].set_field("Num Children", NifValue::UInt(children.len() as u64));
    nif_out.blocks[root_id].set_field("Children", NifValue::Array(children));

    nif_out.header.footer_roots = vec![root_id as i32];

    let nif_bytes = nif_out
        .to_bytes()
        .map_err(|error| format!("starfield_write: failed to serialize output NIF: {error}"))?;

    Ok(StarfieldMeshOut {
        nif_bytes,
        mesh_files,
        collision_fallback,
    })
}

/// FO4 `NiLight` Dimmer is a 0..~2 multiplier; vanilla Starfield lights carry physical values (100 at a 2 m radius,
/// beam end lights 150-300).
/// shortcut: one linear factor read off those vanilla lights; calibrate against in-game FO4 glow brightness when
/// lights are tuned.
const FO4_LIGHT_DIMMER_TO_SF: f64 = 100.0;

/// A FO4 `NiPointLight` as the vanilla Starfield one (`Specular Color.r` is the radius), at its FO4 world transform
/// under the root, radius and position in metres.
/// shortcut: the FO4 flicker/pulse controllers are dropped (a steady light); port them as `NiLight*Controller`s if
/// the flicker matters.
fn emit_point_light(nif_out: &mut NifFile, nif_in: &NifFile, id: usize) -> usize {
    let source = &nif_in.blocks[id];
    let world = nif_in.world_transform(id);
    let number = |name: &str| value_f64(source.get_field(name)).unwrap_or(0.0);
    let color = |name: &str| source.get_field(name).and_then(color3_value).unwrap_or([0.0; 3]);
    let radius = f64::from(color("Specular Color")[0]) * world.scale * f64::from(FO4_TO_SF_SPATIAL);
    let mut fields = IndexMap::new();
    fields.insert("Name".to_string(), NifValue::String(string_field(source, "Name").unwrap_or_default()));
    fields.insert("Num Extra Data List".to_string(), NifValue::UInt(0));
    fields.insert("Extra Data List".to_string(), NifValue::Array(Vec::new()));
    fields.insert("Controller".to_string(), NifValue::Ref(-1));
    fields.insert("Flags".to_string(), NifValue::UInt(14));
    fields.insert("Translation".to_string(), NifValue::Vec3(world.translation.map(|v| v as f32 * FO4_TO_SF_SPATIAL)));
    fields.insert("Rotation".to_string(), NifValue::Matrix33(world.rotation.map(|row| row.map(|v| v as f32))));
    fields.insert("Scale".to_string(), NifValue::Float(1.0));
    fields.insert("Collision Object".to_string(), NifValue::Ref(-1));
    fields.insert("Dimmer".to_string(), NifValue::Float(number("Dimmer") * FO4_LIGHT_DIMMER_TO_SF));
    fields.insert("Ambient Color".to_string(), color3(color("Ambient Color")));
    fields.insert("Diffuse Color".to_string(), color3(color("Diffuse Color")));
    fields.insert("Specular Color".to_string(), color3([radius as f32, 0.0, 0.0]));
    for attenuation in ["Constant Attenuation", "Linear Attenuation", "Quadratic Attenuation"] {
        fields.insert(attenuation.to_string(), NifValue::Float(number(attenuation)));
    }
    nif_out.add_block("NiPointLight", Some(fields))
}

fn color3(rgb: [f32; 3]) -> NifValue {
    NifValue::Struct(["r", "g", "b"].into_iter().zip(rgb).map(|(k, v)| (k.to_string(), NifValue::Float(f64::from(v)))).collect())
}

/// FO4 connect points on a flattened static: each parent point hangs off the root at its FO4
/// world transform (the static writer keeps no intermediate nodes). Returns the extra-data refs.
fn emit_root_connect_points(nif_out: &mut NifFile, nif_in: &NifFile, parents: &[(String, String, Xf)], children: Vec<String>) -> Vec<NifValue> {
    let mut extra = Vec::new();
    if !parents.is_empty() {
        let root = crate::weapon_assembly::root_of(nif_in);
        let rows: Vec<NifValue> = parents
            .iter()
            .map(|(point, parent, t)| {
                let node = (!parent.is_empty()).then(|| (0..nif_in.blocks.len()).find(|&id| string_field(&nif_in.blocks[id], "Name").as_deref() == Some(parent.as_str()))).flatten();
                let world = nif_in.world_transform(node.unwrap_or(root)).compose(t);
                let [x, y, z, w] = crate::bone_edit::quat_util::mat_to_quat(&world.rotation);
                let mut f = IndexMap::new();
                f.insert("Parent".to_string(), NifValue::String(String::new()));
                f.insert("Name".to_string(), NifValue::String(point.clone()));
                f.insert("Rotation".to_string(), NifValue::Quaternion([w, x, y, z].map(|v| v as f32)));
                f.insert("Translation".to_string(), NifValue::Vec3(world.translation.map(|v| v as f32 * FO4_TO_SF_SPATIAL)));
                f.insert("Scale".to_string(), NifValue::Float(world.scale));
                NifValue::Struct(f)
            })
            .collect();
        let mut fields = IndexMap::new();
        fields.insert("Name".to_string(), NifValue::String("CPA".to_string()));
        fields.insert("Num Connect Points".to_string(), NifValue::UInt(rows.len() as u64));
        fields.insert("Connect Points".to_string(), NifValue::Array(rows));
        extra.push(NifValue::Ref(nif_out.add_block("BSConnectPoint::Parents", Some(fields)) as i32));
    }
    if !children.is_empty() {
        let mut fields = IndexMap::new();
        fields.insert("Name".to_string(), NifValue::String("CPT".to_string()));
        fields.insert("Skinned".to_string(), NifValue::Bool(false));
        fields.insert("Num Points".to_string(), NifValue::UInt(children.len() as u64));
        fields.insert("Point Name".to_string(), NifValue::Array(children.into_iter().map(NifValue::String).collect()));
        extra.push(NifValue::Ref(nif_out.add_block("BSConnectPoint::Children", Some(fields)) as i32));
    }
    extra
}

fn emit_shape(
    nif_out: &mut NifFile,
    shape: &ExtractedShape,
    index: usize,
    mat_path_for: &dyn Fn(&NifBlock) -> String,
    root_id: usize,
    mesh_files: &mut Vec<(String, Vec<u8>)>,
) -> usize {
    let mesh_bytes = build_mesh_bytes(shape);
    let (folder, file) = mesh_path_from_bytes(&mesh_bytes, index);
    let mesh_ref = format!("{folder}\\{file}");
    mesh_files.push((format!("geometries/{folder}/{file}.mesh"), mesh_bytes));

    let mat_rel = mat_path_for(shape.source_block);
    let mat_path_bs = mat_rel.replace('/', "\\");
    let material_id =
        materials_native::cdb::bethesda_crc32(mat_path_bs.to_ascii_lowercase().as_bytes());

    let shader_id = nif_out.add_block("BSLightingShaderProperty", None);
    nif_out.blocks[shader_id].set_field("Name", NifValue::String(mat_path_bs));

    let mut extra_fields = IndexMap::new();
    extra_fields.insert(
        "Name".to_string(),
        NifValue::String("MaterialID".to_string()),
    );
    extra_fields.insert(
        "Integer Data".to_string(),
        NifValue::UInt(material_id as u64),
    );
    let extra_id = nif_out.add_block("NiIntegerExtraData", Some(extra_fields));

    let geo_id = nif_out.add_block("BSGeometry", None);
    let indices_size = (shape.triangles.len() * 3) as u32;
    let num_verts = shape.positions.len() as u32;
    {
        let block = &mut nif_out.blocks[geo_id];
        block.set_field(
            "Name",
            NifValue::String(format!("{}:{}", shape.name, index)),
        );
        block.set_field("Flags", NifValue::UInt(14));
        block.set_field("Translation", NifValue::Vec3(shape.translation));
        block.set_field("Rotation", NifValue::Matrix33(shape.rotation));
        block.set_field("Scale", NifValue::Float(shape.scale as f64));
        block.set_field("Collision Object", NifValue::Ref(-1));
        block.set_field("Bounding Sphere", bounding_sphere_value(&shape.positions));
        block.set_field("Bounding Box", bounding_box_value(&shape.positions));
        block.set_field("Skin", NifValue::Ref(-1));
        block.set_field("Shader Property", NifValue::Ref(shader_id as i32));
        block.set_field("Alpha Property", NifValue::Ref(-1));
        block.set_field("Controller", NifValue::Ref(-1));
        block.set_field("Num Extra Data List", NifValue::UInt(1));
        block.set_field(
            "Extra Data List",
            NifValue::Array(vec![NifValue::Ref(extra_id as i32)]),
        );
        block.set_field(
            "Meshes",
            NifValue::Array(vec![
                mesh_array_slot_populated(indices_size, num_verts, &mesh_ref),
                mesh_array_slot_empty(),
                mesh_array_slot_empty(),
                mesh_array_slot_empty(),
            ]),
        );
    }
    if let Some(skin) = &shape.skin {
        add_skin_blocks(nif_out, geo_id, extra_id, root_id, shape, skin);
    }
    geo_id
}

/// FO4 animated weapon node -> the Starfield node the character's weapon clips drive (`.af` tracks name nodes by a
/// case-sensitive CRC-32: `Trigger`, not `TRIGGER`). The magazine takes the node its grip's reload moves
/// ([`MAGAZINE_NODES`]); `WeaponMagazineChild1` rides `Magazine01` unless that is the magazine. Unlisted FO4 nodes
/// have no counterpart: their shapes stay static on the body node.
pub const WEAPON_NODE_RENAMES: &[(&str, &str)] = &[("WeaponTrigger", "Trigger"), ("WeaponBolt", "MiscB02"), ("WeaponExtra1", "MiscB03")];

/// The node each generic 1st-person grip `reload.af` moves as the magazine (`grippistol`, `gripextended`,
/// `gripheavy`); grips with no part tracks take `Magazine`.
pub const MAGAZINE_NODES: [&str; 3] = ["Magazine", "Magazine01", "Magazine02"];

fn weapon_node_rename<'a>(fo4: &str, magazine: &'a str) -> Option<&'a str> {
    match fo4 {
        "WeaponMagazine" => Some(magazine),
        "WeaponMagazineChild1" => (magazine != "Magazine01").then_some("Magazine01"),
        _ => WEAPON_NODE_RENAMES.iter().find(|(f, _)| *f == fo4).map(|(_, sf)| *sf),
    }
}

/// Vanilla Starfield weapon root `BSXFlags` (Beowulf.nif, combatknife.nif).
const WEAPON_BSX_FLAGS: u64 = 74;
const SGO_KEEP: &str = "sgoKeep";
const PROJECTILE_NODE: &str = "ProjectileNode";
const PROJECTILE_POINT: &str = "P-ProjectileNode";

pub type Xf = crate::operations::nif_file_ext::Transform;

fn inverse(t: &Xf) -> Xf {
    let mut rotation = [[0.0; 3]; 3];
    for (i, row) in rotation.iter_mut().enumerate() {
        for (j, cell) in row.iter_mut().enumerate() {
            *cell = t.rotation[j][i];
        }
    }
    let inv = Xf { rotation, translation: [0.0; 3], scale: 1.0 / t.scale };
    let back = inv.apply(t.translation);
    Xf { translation: back.map(|v| -v), ..inv }
}

fn set_node_transform(block: &mut NifBlock, t: &Xf) {
    block.set_field("Translation", NifValue::Vec3(t.translation.map(|v| v as f32 * FO4_TO_SF_SPATIAL)));
    block.set_field("Rotation", NifValue::Matrix33(t.rotation.map(|row| row.map(|v| v as f32))));
    block.set_field("Scale", NifValue::Float(t.scale));
}

fn add_node(nif_out: &mut NifFile, name: &str, t: &Xf, keep: bool) -> usize {
    let id = nif_out.add_block("NiNode", None);
    let block = &mut nif_out.blocks[id];
    block.set_field("Name", NifValue::String(name.to_string()));
    block.set_field("Flags", NifValue::UInt(14));
    block.set_field("Collision Object", NifValue::Ref(-1));
    set_node_transform(block, t);
    if keep {
        let mut fields = IndexMap::new();
        fields.insert("Name".to_string(), NifValue::String(SGO_KEEP.to_string()));
        fields.insert("String Data".to_string(), NifValue::String(SGO_KEEP.to_string()));
        let extra = nif_out.add_block("NiStringExtraData", Some(fields));
        nif_out.blocks[id].set_field("Num Extra Data List", NifValue::UInt(1));
        nif_out.blocks[id].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(extra as i32)]));
    }
    id
}

fn set_children(nif_out: &mut NifFile, id: usize, children: Vec<NifValue>) {
    nif_out.blocks[id].set_field("Num Children", NifValue::UInt(children.len() as u64));
    nif_out.blocks[id].set_field("Children", NifValue::Array(children));
}

/// FO4 collision bodies in weapon-root metres: each system's hulls moved by the world transform of the node owning
/// its collision object.
fn weapon_collision_prims(nif_in: &NifFile) -> Vec<CollisionPrim> {
    (0..nif_in.blocks.len()).flat_map(|node| node_collision_prims(nif_in, node, &nif_in.world_transform(node))).collect()
}

fn node_collision_prims(nif_in: &NifFile, node: usize, frame: &Xf) -> Vec<CollisionPrim> {
    let Some(co) = nif_in.ref_index(node, "Collision Object") else { return Vec::new() };
    let Some(phys) = nif_in.ref_index(co, "Data") else { return Vec::new() };
    let Some(blob) = nif_in.blocks[phys].get_field("Binary Data").and_then(|d| crate::cloth::byte_array_to_bytes(d).ok()) else { return Vec::new() };
    let Ok(meshes) = havok_native::collision::extract_preview_meshes_from_blob(&blob, 1.0, None) else { return Vec::new() };
    let metres = Xf { translation: frame.translation.map(|v| v * FO4_TO_SF_SPATIAL as f64), ..*frame };
    let place = |verts: Vec<[f32; 3]>| verts.iter().map(|v| metres.apply(v.map(f64::from)).map(|c| c as f32)).collect();
    meshes
        .into_iter()
        .filter_map(starfield_collision::prim_from_preview)
        .map(|prim| match prim {
            CollisionPrim::ConvexHull { verts } => CollisionPrim::ConvexHull { verts: place(verts) },
            CollisionPrim::Mesh { verts, triangles } => CollisionPrim::Mesh { verts: place(verts), triangles },
            CollisionPrim::Box { .. } => prim,
        })
        .collect()
}

/// A FO4 weapon NIF in the vanilla Starfield weapon layout: root `WEAPON` (`sgoKeep` + `BSX` + the connect points)
/// holding `ProjectileNode`, one `Body` node with the static shapes and the collision (WEAPON layer, dynamic), and
/// one `sgoKeep` node per [`WEAPON_NODE_RENAMES`] node with the shapes it moves. Every node sits at its FO4 world
/// transform, one level deep. A parent connect point hangs off the moving node it sat under, else `Body`. `build`
/// is the assembled default build of a modular base (else `nif_in`): collision and projectile origin come from it.
pub fn convert_fo4_weapon_nif_to_starfield(
    nif_in: &NifFile,
    build: &NifFile,
    mat_path_for: &dyn Fn(&NifBlock) -> String,
    magazine: &str,
) -> Result<StarfieldMeshOut, String> {
    let parents = nif_in.parent_map();
    let name = |id: usize| nif_in.blocks.get(id).and_then(|b| string_field(b, "Name")).unwrap_or_default();
    let renamed = |id: usize| weapon_node_rename(&name(id), magazine);
    let group_of = |mut id: usize| loop {
        if renamed(id).is_some() {
            return Some(id);
        }
        id = *parents.get(&id)?;
    };

    let mut nif_out = NifFile { header: new_starfield_header(), ..NifFile::default() };
    let root_id = add_node(&mut nif_out, "WEAPON", &Xf::IDENTITY, false);
    let mut root_children = Vec::new();

    // Several parts may carry one; the projectile leaves from the frontmost (FO4 +Y is forward).
    let projectile = (0..build.blocks.len())
        .filter(|id| build.blocks.get(*id).and_then(|b| string_field(b, "Name")).as_deref() == Some(PROJECTILE_NODE))
        .map(|id| build.world_transform(id))
        .max_by(|a, b| a.translation[1].total_cmp(&b.translation[1]));
    if let Some(t) = projectile {
        root_children.push(NifValue::Ref(add_node(&mut nif_out, PROJECTILE_NODE, &t, true) as i32));
    }

    let body_id = add_node(&mut nif_out, "Body", &Xf::IDENTITY, false);
    root_children.push(NifValue::Ref(body_id as i32));
    let mut groups: Vec<(usize, usize, Xf, Vec<NifValue>)> = Vec::new();
    for id in (0..nif_in.blocks.len()).filter(|id| renamed(*id).is_some()) {
        let sf = renamed(id).unwrap_or_default();
        if groups.iter().any(|(_, out, ..)| name_of_out(&nif_out, *out) == sf) {
            continue;
        }
        let world = nif_in.world_transform(id);
        let out = add_node(&mut nif_out, sf, &world, true);
        groups.push((id, out, world, Vec::new()));
    }
    // Vanilla bases carry the `ProjectileNode` node and parts a `P-ProjectileNode` point, never both:
    // a FO4 base with both would spawn a second projectile origin in game.
    let point_rows: Vec<NifValue> = crate::weapon_assembly::parent_points(nif_in)
        .into_iter()
        .filter(|(point, ..)| projectile.is_none() || !point.eq_ignore_ascii_case(PROJECTILE_POINT))
        .map(|(point, parent, t)| {
            let node = (!parent.is_empty()).then(|| (0..nif_in.blocks.len()).find(|id| name(*id) == parent)).flatten();
            let world = nif_in.world_transform(node.unwrap_or_else(|| crate::weapon_assembly::root_of(nif_in))).compose(&t);
            let group = node.and_then(group_of).and_then(|g| groups.iter().find(|(src, ..)| *src == g));
            let (parent, local) = match group {
                Some((_, out, gw, _)) => (name_of_out(&nif_out, *out), inverse(gw).compose(&world)),
                None => ("Body".to_string(), world),
            };
            let [x, y, z, w] = crate::bone_edit::quat_util::mat_to_quat(&local.rotation);
            let mut f = IndexMap::new();
            f.insert("Parent".to_string(), NifValue::String(parent));
            f.insert("Name".to_string(), NifValue::String(point));
            f.insert("Rotation".to_string(), NifValue::Quaternion([w, x, y, z].map(|v| v as f32)));
            f.insert("Translation".to_string(), NifValue::Vec3(local.translation.map(|v| v as f32 * FO4_TO_SF_SPATIAL)));
            f.insert("Scale".to_string(), NifValue::Float(local.scale));
            NifValue::Struct(f)
        })
        .collect();
    let child_points = crate::weapon_assembly::child_points(nif_in);

    let mut mesh_files = Vec::new();
    let mut body_children = Vec::new();
    let mut index = 0;
    for (id, block) in nif_in.blocks.iter().enumerate() {
        let Some(shape) = extract_shape(block) else { continue };
        let world = nif_in.world_transform(id);
        let group = group_of(id).and_then(|g| groups.iter_mut().find(|(src, ..)| *src == g));
        let local = group.as_ref().map_or(world, |(_, _, gw, _)| inverse(gw).compose(&world));
        for mut part in split_oversized(shape, MAX_MESH_VERTS) {
            part.translation = local.translation.map(|v| v as f32 * FO4_TO_SF_SPATIAL);
            part.rotation = local.rotation.map(|row| row.map(|v| v as f32));
            part.scale = local.scale as f32;
            let geo = NifValue::Ref(emit_shape(&mut nif_out, &part, index, mat_path_for, root_id, &mut mesh_files) as i32);
            index += 1;
            match group_of(id).and_then(|g| groups.iter_mut().find(|(src, ..)| *src == g)) {
                Some((.., children)) => children.push(geo),
                None => body_children.push(geo),
            }
        }
    }
    // A modular base (FO4 `*Dummy*.nif`) may be connect points only.
    if index == 0 && point_rows.is_empty() {
        return Err(no_render_geometry(nif_in));
    }
    for (_, out, _, children) in std::mem::take(&mut groups) {
        set_children(&mut nif_out, out, children);
        root_children.push(NifValue::Ref(out as i32));
    }

    let prims = weapon_collision_prims(build);
    let collision = starfield_collision::emit_starfield_weapon_collision(&prims)?;
    let collision_fallback = collision.is_none();
    let mut bsx = WEAPON_BSX_FLAGS;
    match collision {
        Some(out) => {
            let phys_id = nif_out.add_block("bhkPhysicsSystem", None);
            nif_out.blocks[phys_id].set_field("Binary Data", crate::cloth::bytes_to_byte_array(&out.physics_system_binary_data));
            let mut co_fields = IndexMap::new();
            co_fields.insert("Target".to_string(), NifValue::Ref(body_id as i32));
            co_fields.insert("Flags".to_string(), NifValue::UInt(out.collision_object_flags as u64));
            co_fields.insert("Data".to_string(), NifValue::Ref(phys_id as i32));
            co_fields.insert("Body ID".to_string(), NifValue::UInt(out.body_id as u64));
            let co_id = nif_out.add_block("bhkNPCollisionObject", Some(co_fields));
            nif_out.blocks[body_id].set_field("Collision Object", NifValue::Ref(co_id as i32));
        }
        None => bsx &= !starfield_collision::BSX_HAVOK_FLAG,
    }
    set_children(&mut nif_out, body_id, body_children);

    let mut keep_fields = IndexMap::new();
    keep_fields.insert("Name".to_string(), NifValue::String(SGO_KEEP.to_string()));
    keep_fields.insert("String Data".to_string(), NifValue::String(SGO_KEEP.to_string()));
    let keep_id = nif_out.add_block("NiStringExtraData", Some(keep_fields));
    let mut bsx_fields = IndexMap::new();
    bsx_fields.insert("Name".to_string(), NifValue::String("BSX".to_string()));
    bsx_fields.insert("Integer Data".to_string(), NifValue::UInt(bsx));
    let bsx_id = nif_out.add_block("BSXFlags", Some(bsx_fields));
    let mut extra = vec![NifValue::Ref(keep_id as i32), NifValue::Ref(bsx_id as i32)];
    if !point_rows.is_empty() {
        let mut fields = IndexMap::new();
        fields.insert("Name".to_string(), NifValue::String("CPA".to_string()));
        fields.insert("Num Connect Points".to_string(), NifValue::UInt(point_rows.len() as u64));
        fields.insert("Connect Points".to_string(), NifValue::Array(point_rows));
        extra.push(NifValue::Ref(nif_out.add_block("BSConnectPoint::Parents", Some(fields)) as i32));
    }
    if !child_points.is_empty() {
        let mut fields = IndexMap::new();
        fields.insert("Name".to_string(), NifValue::String("CPT".to_string()));
        fields.insert("Skinned".to_string(), NifValue::Bool(false));
        fields.insert("Num Points".to_string(), NifValue::UInt(child_points.len() as u64));
        fields.insert("Point Name".to_string(), NifValue::Array(child_points.into_iter().map(NifValue::String).collect()));
        extra.push(NifValue::Ref(nif_out.add_block("BSConnectPoint::Children", Some(fields)) as i32));
    }
    nif_out.blocks[root_id].set_field("Num Extra Data List", NifValue::UInt(extra.len() as u64));
    nif_out.blocks[root_id].set_field("Extra Data List", NifValue::Array(extra));
    set_children(&mut nif_out, root_id, root_children);
    nif_out.header.footer_roots = vec![root_id as i32];

    let nif_bytes = nif_out.to_bytes().map_err(|error| format!("starfield_write: failed to serialize output NIF: {error}"))?;
    Ok(StarfieldMeshOut { nif_bytes, mesh_files, collision_fallback })
}

/// A FO4 NIF whose `animated` nodes (the targets of its `Open`/`Close` sequences) an animation moves, in the vanilla
/// Starfield animated-door layout: one `sgoKeep` node per animated node (named as in FO4, so the `.rig` bones bind
/// to them) under its nearest animated ancestor, holding the shapes it moves and its ANIMSTATIC collision;
/// everything else static on the root. Each node sits at its FO4 transform relative to its new parent.
pub fn convert_fo4_animated_nif_to_starfield(
    nif_in: &NifFile,
    mat_path_for: &dyn Fn(&NifBlock) -> String,
    animated: &[usize],
) -> Result<StarfieldMeshOut, String> {
    let groups = animated_rest_pose(nif_in, animated);
    let parents = nif_in.parent_map();
    let group_of = |mut id: usize| loop {
        if let Some(at) = groups.iter().position(|g| g.node == id) {
            return Some(at);
        }
        id = *parents.get(&id)?;
    };
    let root_name = nif_in.blocks.iter().find(|b| matches!(b.type_name.as_str(), "NiNode" | "BSFadeNode")).and_then(|b| string_field(b, "Name")).unwrap_or_default();
    let mut nif_out = NifFile { header: new_starfield_header(), ..NifFile::default() };
    let root_id = add_node(&mut nif_out, &root_name, &Xf::IDENTITY, false);
    let out_ids: Vec<usize> = groups.iter().map(|g| add_node(&mut nif_out, &g.name, &g.local, true)).collect();
    let mut children: Vec<Vec<NifValue>> = vec![Vec::new(); groups.len() + 1];
    for (at, group) in groups.iter().enumerate() {
        children[group.parent.map_or(0, |p| p + 1)].push(NifValue::Ref(out_ids[at] as i32));
    }

    let mut mesh_files = Vec::new();
    let mut shapes: Vec<Vec<ExtractedShape>> = (0..=groups.len()).map(|_| Vec::new()).collect();
    for (id, block) in nif_in.blocks.iter().enumerate() {
        let Some(shape) = extract_shape(block) else { continue };
        let group = parents.get(&id).and_then(|p| group_of(*p));
        let world = nif_in.world_transform(id);
        let local = group.map_or(world, |g| inverse(&groups[g].world).compose(&world));
        for mut part in split_oversized(shape, MAX_MESH_VERTS) {
            part.translation = local.translation.map(|v| v as f32 * FO4_TO_SF_SPATIAL);
            part.rotation = local.rotation.map(|row| row.map(|v| v as f32));
            part.scale = local.scale as f32;
            shapes[group.map_or(0, |g| g + 1)].push(part);
        }
    }
    if shapes.iter().all(Vec::is_empty) {
        return Err(no_render_geometry(nif_in));
    }
    let mut index = 0;
    for (slot, list) in shapes.iter().enumerate() {
        for shape in list {
            let geo = emit_shape(&mut nif_out, shape, index, mat_path_for, root_id, &mut mesh_files);
            children[slot].push(NifValue::Ref(geo as i32));
            index += 1;
        }
    }

    let mut prims: Vec<Vec<CollisionPrim>> = vec![Vec::new(); groups.len() + 1];
    for node in 0..nif_in.blocks.len() {
        let group = group_of(node);
        let world = nif_in.world_transform(node);
        let frame = group.map_or(world, |g| inverse(&groups[g].world).compose(&world));
        prims[group.map_or(0, |g| g + 1)].extend(node_collision_prims(nif_in, node, &frame));
    }
    let mut collision_fallback = false;
    let mut bsx: u64 = 0;
    for (slot, slot_prims) in prims.iter_mut().enumerate() {
        // A moving part without decodable FO4 hulls still has to block: its shapes' box.
        if slot > 0 && slot_prims.is_empty() && !shapes[slot].is_empty() {
            slot_prims.push(aabb_collision_prim(&shapes[slot]));
            collision_fallback = true;
        }
        let out = if slot == 0 { starfield_collision::emit_starfield_collision(slot_prims)? } else { starfield_collision::emit_starfield_animated_collision(slot_prims)? };
        let Some(out) = out else { continue };
        let owner = if slot == 0 { root_id } else { out_ids[slot - 1] };
        let phys_id = nif_out.add_block("bhkPhysicsSystem", None);
        nif_out.blocks[phys_id].set_field("Binary Data", crate::cloth::bytes_to_byte_array(&out.physics_system_binary_data));
        let mut co_fields = IndexMap::new();
        co_fields.insert("Target".to_string(), NifValue::Ref(owner as i32));
        co_fields.insert("Flags".to_string(), NifValue::UInt(out.collision_object_flags as u64));
        co_fields.insert("Data".to_string(), NifValue::Ref(phys_id as i32));
        co_fields.insert("Body ID".to_string(), NifValue::UInt(out.body_id as u64));
        let co_id = nif_out.add_block("bhkNPCollisionObject", Some(co_fields));
        nif_out.blocks[owner].set_field("Collision Object", NifValue::Ref(co_id as i32));
        bsx |= out.bsx_flags_value;
    }

    let mut bsx_fields = IndexMap::new();
    bsx_fields.insert("Name".to_string(), NifValue::String("BSX".to_string()));
    bsx_fields.insert("Integer Data".to_string(), NifValue::UInt(bsx));
    let bsx_id = nif_out.add_block("BSXFlags", Some(bsx_fields));
    nif_out.blocks[root_id].set_field("Num Extra Data List", NifValue::UInt(1));
    nif_out.blocks[root_id].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(bsx_id as i32)]));
    for (slot, list) in children.into_iter().enumerate() {
        set_children(&mut nif_out, if slot == 0 { root_id } else { out_ids[slot - 1] }, list);
    }
    nif_out.header.footer_roots = vec![root_id as i32];
    let nif_bytes = nif_out.to_bytes().map_err(|error| format!("starfield_write: failed to serialize output NIF: {error}"))?;
    Ok(StarfieldMeshOut { nif_bytes, mesh_files, collision_fallback })
}

#[derive(Debug, Clone)]
pub struct AnimatedNode {
    pub node: usize,
    pub name: String,
    /// Index of its nearest animated ancestor in the returned list; `None` = the root.
    pub parent: Option<usize>,
    pub world: Xf,
    /// Transform under `parent` (FO4 units): the rig's reference pose.
    pub local: Xf,
    /// Maps the FO4 node's own local transform to `local`'s frame: `local = parent_frame * fo4 local`
    /// (the static FO4 nodes between it and `parent`).
    pub parent_frame: Xf,
}

/// `animated` (FO4 node ids) parents first, each placed under its nearest animated ancestor.
pub fn animated_rest_pose(nif_in: &NifFile, animated: &[usize]) -> Vec<AnimatedNode> {
    let parents = nif_in.parent_map();
    let depth = |mut id: usize| {
        let mut depth = 0;
        while let Some(p) = parents.get(&id) {
            (id, depth) = (*p, depth + 1);
        }
        depth
    };
    let mut order: Vec<usize> = animated.to_vec();
    order.sort_by_key(|id| (depth(*id), *id));
    order.dedup();
    let mut nodes: Vec<AnimatedNode> = Vec::new();
    for id in order {
        let mut up = parents.get(&id).copied();
        let parent = loop {
            match up {
                Some(p) => match nodes.iter().position(|n| n.node == p) {
                    Some(at) => break Some(at),
                    None => up = parents.get(&p).copied(),
                },
                None => break None,
            }
        };
        let world = nif_in.world_transform(id);
        let parent_world = parent.map_or(Xf::IDENTITY, |at| nodes[at].world);
        let fo4_parent_world = parents.get(&id).map_or(Xf::IDENTITY, |p| nif_in.world_transform(*p));
        nodes.push(AnimatedNode {
            node: id,
            name: nif_in.blocks.get(id).and_then(|b| string_field(b, "Name")).unwrap_or_default(),
            parent,
            world,
            local: inverse(&parent_world).compose(&world),
            parent_frame: inverse(&parent_world).compose(&fo4_parent_world),
        });
    }
    nodes
}

fn name_of_out(nif: &NifFile, id: usize) -> String {
    nif.blocks.get(id).and_then(|b| string_field(b, "Name")).unwrap_or_default()
}

fn new_starfield_header() -> NifHeader {
    NifHeader {
        header_string: "Gamebryo File Format, Version 20.2.0.7".to_string(),
        version: (20, 2, 0, 7),
        version_packed: 0x1402_0007,
        endian_type: 1,
        user_version: 12,
        bs_version: 175,
        // Header table: Author = "\0" (length-1 string holding one NUL byte).
        creator: "\0".to_string(),
        export_info: vec!["\0".to_string()],
        // Unknown Data (ExportDataSF, BSVer >= 170) = Length 1, Value [0x00]: the empty form (89/600
        // vanilla NIFs have it).
        sf_export_data: vec![0u8],
        ..Default::default()
    }
}

#[derive(Clone)]
struct ExtractedShape<'a> {
    name: String,
    /// Node translation, already ÷ `HAVOK_SCALE` (FO4_TO_SF_SPATIAL applied once).
    translation: [f32; 3],
    rotation: [[f32; 3]; 3],
    scale: f32,
    /// Local vertex positions, already ÷ `HAVOK_SCALE`.
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    tangents: Vec<[f32; 3]>,
    bitangents: Vec<[f32; 3]>,
    uvs: Vec<[f32; 2]>,
    /// Same length as `positions`; only emitted into `.mesh` when `has_vertex_colors`.
    vertex_colors: Vec<[u8; 4]>,
    has_vertex_colors: bool,
    triangles: Vec<[u32; 3]>,
    source_block: &'a NifBlock,
    skin: Option<ShapeSkin>,
}

#[derive(Clone)]
struct ShapeSkin {
    bones: Vec<String>,
    /// Model metres → bone space, parallel to `bones`.
    binds: Vec<BindMatrix>,
    /// Per vertex `(palette index, weight)`, heaviest first, summing to 1.
    influences: Vec<Vec<(usize, f32)>>,
}

/// Replace a skinned shape's geometry with its Starfield-rig rebind (model-space metres, so
/// the shape transform becomes identity) and attach the skin palette.
fn rebind_shape(rig: &SfHumanRig, nif: &NifFile, shape: &mut ExtractedShape) -> Result<(), String> {
    let Some(skinned) = rig
        .rebind(nif, shape.source_block, &shape.positions, &shape.normals, &shape.tangents, &shape.bitangents)
        .map_err(|error| format!("starfield_write: shape {}: {error}", shape.name))?
    else {
        return Ok(());
    };
    shape.positions = skinned.positions;
    shape.normals = skinned.normals;
    shape.tangents = skinned.tangents;
    shape.bitangents = skinned.bitangents;
    shape.translation = [0.0; 3];
    shape.rotation = IDENTITY_MAT3;
    shape.scale = 1.0;
    shape.skin = Some(ShapeSkin {
        bones: skinned.bones,
        binds: skinned.binds,
        influences: skinned.influences,
    });
    Ok(())
}

const IDENTITY_MAT3: [[f32; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

fn extract_shape(block: &NifBlock) -> Option<ExtractedShape<'_>> {
    if !matches!(
        block.type_name.as_str(),
        "BSTriShape" | "BSSubIndexTriShape" | "BSMeshLODTriShape"
    ) {
        return None;
    }
    let entries = value_array(block.get_field("Vertex Data"));
    if entries.is_empty() {
        return None;
    }

    let mut positions = Vec::with_capacity(entries.len());
    let mut normals = Vec::with_capacity(entries.len());
    let mut tangents = Vec::with_capacity(entries.len());
    let mut bitangents = Vec::with_capacity(entries.len());
    let mut uvs = Vec::with_capacity(entries.len());
    let mut vertex_colors = Vec::with_capacity(entries.len());
    let mut has_vertex_colors = false;

    for entry in entries {
        let NifValue::Struct(fields) = entry else {
            continue;
        };
        let position = vec3_value(fields.get("Vertex")).unwrap_or([0.0, 0.0, 0.0]);
        positions.push([
            position[0] * FO4_TO_SF_SPATIAL,
            position[1] * FO4_TO_SF_SPATIAL,
            position[2] * FO4_TO_SF_SPATIAL,
        ]);
        normals.push(vec3_value(fields.get("Normal")).unwrap_or([0.0, 0.0, 1.0]));
        tangents.push(vec3_value(fields.get("Tangent")).unwrap_or([1.0, 0.0, 0.0]));
        bitangents.push([
            value_f64(fields.get("Bitangent X")).unwrap_or(0.0) as f32,
            value_f64(fields.get("Bitangent Y")).unwrap_or(0.0) as f32,
            value_f64(fields.get("Bitangent Z")).unwrap_or(0.0) as f32,
        ]);
        uvs.push(fields.get("UV").and_then(uv_value).unwrap_or([0.0, 0.0]));
        if let Some(color) = fields.get("Vertex Colors").and_then(color4_value) {
            has_vertex_colors = true;
            vertex_colors.push([
                (color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                (color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                (color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                (color[3].clamp(0.0, 1.0) * 255.0).round() as u8,
            ]);
        } else {
            vertex_colors.push([255, 255, 255, 255]);
        }
    }

    let triangles: Vec<[u32; 3]> = value_array(block.get_field("Triangles"))
        .iter()
        .filter_map(triangle_from_value)
        .collect();

    let translation = vec3_value(block.get_field("Translation"))
        .map(|t| {
            [
                t[0] * FO4_TO_SF_SPATIAL,
                t[1] * FO4_TO_SF_SPATIAL,
                t[2] * FO4_TO_SF_SPATIAL,
            ]
        })
        .unwrap_or([0.0, 0.0, 0.0]);
    let rotation = match block.get_field("Rotation") {
        Some(NifValue::Matrix33(m)) => *m,
        _ => IDENTITY_MAT3,
    };
    let scale = value_f64(block.get_field("Scale")).unwrap_or(1.0) as f32;
    let name = string_field(block, "Name").unwrap_or_default();

    Some(ExtractedShape {
        name,
        translation,
        rotation,
        scale,
        positions,
        normals,
        tangents,
        bitangents,
        uvs,
        vertex_colors,
        has_vertex_colors,
        triangles,
        source_block: block,
        skin: None,
    })
}

/// Splits a shape over `max_verts` vertices into several self-contained shapes with local-indexed vertex arrays
/// (`.mesh` indices are `u16`). Triangles are consumed in order; a new batch starts only when the next triangle
/// would push the unique-vertex count over `max_verts`.
fn split_oversized(shape: ExtractedShape<'_>, max_verts: usize) -> Vec<ExtractedShape<'_>> {
    if shape.positions.len() <= max_verts {
        return vec![shape];
    }

    let mut out = Vec::new();
    let mut remap: HashMap<u32, u32> = HashMap::new();
    let mut current = empty_like(&shape);

    for triangle in &shape.triangles {
        let new_count = triangle
            .iter()
            .filter(|vertex| !remap.contains_key(vertex))
            .count();
        if !remap.is_empty() && remap.len() + new_count > max_verts {
            out.push(std::mem::replace(&mut current, empty_like(&shape)));
            remap.clear();
        }

        let mapped = triangle.map(|vertex| *remap.entry(vertex).or_insert_with(|| copy_vertex(&shape, &mut current, vertex)));
        current.triangles.push(mapped);
    }

    if !current.positions.is_empty() {
        out.push(current);
    }
    out
}

fn copy_vertex(from: &ExtractedShape<'_>, to: &mut ExtractedShape<'_>, vertex: u32) -> u32 {
    let index = to.positions.len() as u32;
    let v = vertex as usize;
    to.positions.push(from.positions[v]);
    to.normals.push(from.normals[v]);
    to.tangents.push(from.tangents[v]);
    to.bitangents.push(from.bitangents[v]);
    to.uvs.push(from.uvs[v]);
    to.vertex_colors.push(from.vertex_colors[v]);
    if let (Some(to), Some(from)) = (&mut to.skin, &from.skin) {
        to.influences.push(from.influences[v].clone());
    }
    index
}

/// Simplifies `shape` to about `ratio` of its triangles and drops the vertices no triangle uses.
/// A shape the simplifier cannot reduce is returned unchanged.
fn decimate_shape(shape: ExtractedShape<'_>, ratio: f32) -> ExtractedShape<'_> {
    let indices: Vec<u32> = shape.triangles.iter().flatten().copied().collect();
    let target = ((indices.len() as f32 * ratio) as usize / 3 * 3).max(3);
    if target >= indices.len() || shape.positions.len() < 4 {
        return shape;
    }
    let Ok(positions) = meshopt::VertexDataAdapter::new(meshopt::typed_to_bytes(&shape.positions), 12, 0) else {
        return shape;
    };
    let simplified = meshopt::simplify(&indices, &positions, target, 0.05, meshopt::SimplifyOptions::None, None);
    if simplified.len() < 3 || simplified.len() >= indices.len() {
        return shape;
    }
    let mut out = empty_like(&shape);
    let mut remap: HashMap<u32, u32> = HashMap::new();
    for triangle in simplified.chunks_exact(3) {
        let mapped = [triangle[0], triangle[1], triangle[2]]
            .map(|vertex| *remap.entry(vertex).or_insert_with(|| copy_vertex(&shape, &mut out, vertex)));
        out.triangles.push(mapped);
    }
    out
}

fn empty_like<'a>(shape: &ExtractedShape<'a>) -> ExtractedShape<'a> {
    ExtractedShape {
        name: shape.name.clone(),
        translation: shape.translation,
        rotation: shape.rotation,
        scale: shape.scale,
        positions: Vec::new(),
        normals: Vec::new(),
        tangents: Vec::new(),
        bitangents: Vec::new(),
        uvs: Vec::new(),
        vertex_colors: Vec::new(),
        has_vertex_colors: shape.has_vertex_colors,
        triangles: Vec::new(),
        source_block: shape.source_block,
        skin: shape.skin.as_ref().map(|skin| ShapeSkin {
            influences: Vec::new(),
            ..skin.clone()
        }),
    }
}

fn value_array(value: Option<&NifValue>) -> &[NifValue] {
    match value {
        Some(NifValue::Array(items)) => items,
        _ => &[],
    }
}

fn value_f64(value: Option<&NifValue>) -> Option<f64> {
    match value? {
        NifValue::Float(v) => Some(*v),
        NifValue::Int(v) => Some(*v as f64),
        NifValue::UInt(v) => Some(*v as f64),
        _ => None,
    }
}

fn vec3_value(value: Option<&NifValue>) -> Option<[f32; 3]> {
    match value? {
        NifValue::Vec3(v) => Some(*v),
        NifValue::Struct(fields) => Some([
            value_f64(fields.get("x")).unwrap_or(0.0) as f32,
            value_f64(fields.get("y")).unwrap_or(0.0) as f32,
            value_f64(fields.get("z")).unwrap_or(0.0) as f32,
        ]),
        _ => None,
    }
}

fn uv_value(value: &NifValue) -> Option<[f32; 2]> {
    match value {
        NifValue::Struct(fields) => Some([
            value_f64(fields.get("u")).unwrap_or(0.0) as f32,
            value_f64(fields.get("v")).unwrap_or(0.0) as f32,
        ]),
        _ => None,
    }
}

fn color4_value(value: &NifValue) -> Option<[f32; 4]> {
    match value {
        NifValue::Color4(v) => Some(*v),
        NifValue::Struct(fields) => Some([
            value_f64(fields.get("r")).unwrap_or(1.0) as f32,
            value_f64(fields.get("g")).unwrap_or(1.0) as f32,
            value_f64(fields.get("b")).unwrap_or(1.0) as f32,
            value_f64(fields.get("a")).unwrap_or(1.0) as f32,
        ]),
        _ => None,
    }
}

fn color3_value(value: &NifValue) -> Option<[f32; 3]> {
    match value {
        NifValue::Color3(v) => Some(*v),
        NifValue::Struct(fields) => Some(["r", "g", "b"].map(|c| value_f64(fields.get(c)).unwrap_or(0.0) as f32)),
        _ => None,
    }
}

fn triangle_from_value(value: &NifValue) -> Option<[u32; 3]> {
    let NifValue::Struct(fields) = value else {
        return None;
    };
    Some([
        fields.get("v1").map(NifValue::as_i64)? as u32,
        fields.get("v2").map(NifValue::as_i64)? as u32,
        fields.get("v3").map(NifValue::as_i64)? as u32,
    ])
}

fn string_field(block: &NifBlock, name: &str) -> Option<String> {
    match block.get_field(name)? {
        NifValue::String(v) => Some(v.trim_end_matches('\0').to_string()),
        _ => None,
    }
}

fn bounding_box_value(positions: &[[f32; 3]]) -> NifValue {
    let (min, max) = aabb(positions);
    let mut fields = IndexMap::new();
    fields.insert(
        "Center".to_string(),
        NifValue::Vec3([
            (min[0] + max[0]) * 0.5,
            (min[1] + max[1]) * 0.5,
            (min[2] + max[2]) * 0.5,
        ]),
    );
    fields.insert(
        "Dimensions".to_string(),
        NifValue::Vec3([
            (max[0] - min[0]) * 0.5,
            (max[1] - min[1]) * 0.5,
            (max[2] - min[2]) * 0.5,
        ]),
    );
    NifValue::Struct(fields)
}

fn bounding_sphere_value(positions: &[[f32; 3]]) -> NifValue {
    let (min, max) = aabb(positions);
    let center = [
        (min[0] + max[0]) * 0.5,
        (min[1] + max[1]) * 0.5,
        (min[2] + max[2]) * 0.5,
    ];
    let mut radius = 0f32;
    for p in positions {
        let d =
            ((p[0] - center[0]).powi(2) + (p[1] - center[1]).powi(2) + (p[2] - center[2]).powi(2))
                .sqrt();
        if d > radius {
            radius = d;
        }
    }
    let mut fields = IndexMap::new();
    fields.insert("Center".to_string(), NifValue::Vec3(center));
    fields.insert("Radius".to_string(), NifValue::Float(radius as f64));
    NifValue::Struct(fields)
}

fn aabb(positions: &[[f32; 3]]) -> ([f32; 3], [f32; 3]) {
    if positions.is_empty() {
        return ([0.0; 3], [0.0; 3]);
    }
    let mut min = positions[0];
    let mut max = positions[0];
    for p in positions {
        for k in 0..3 {
            if p[k] < min[k] {
                min[k] = p[k];
            }
            if p[k] > max[k] {
                max[k] = p[k];
            }
        }
    }
    (min, max)
}

fn mesh_array_slot_populated(indices_size: u32, num_verts: u32, mesh_ref: &str) -> NifValue {
    let mut mesh = IndexMap::new();
    mesh.insert(
        "Indices Size".to_string(),
        NifValue::UInt(indices_size as u64),
    );
    mesh.insert("Num Verts".to_string(), NifValue::UInt(num_verts as u64));
    mesh.insert("Flags".to_string(), NifValue::UInt(64));
    mesh.insert(
        "Mesh Path".to_string(),
        NifValue::String(mesh_ref.to_string()),
    );

    let mut slot = IndexMap::new();
    slot.insert("Has Mesh".to_string(), NifValue::UInt(1));
    slot.insert("Mesh".to_string(), NifValue::Struct(mesh));
    NifValue::Struct(slot)
}

fn mesh_array_slot_empty() -> NifValue {
    let mut slot = IndexMap::new();
    slot.insert("Has Mesh".to_string(), NifValue::UInt(0));
    NifValue::Struct(slot)
}

/// Vanilla skinned layout: geometry `Extra Data List` = [MaterialID, SkinAttach "SkinBMP" naming the bones];
/// `BSSkin::Instance` with Skeleton Root = scene root and null bone refs (names come from SkinAttach);
/// `BSSkin::BoneData` per bone {Bounding Sphere (bone space), Rotation, Translation, Scale} = inverse bind in
/// metres.
fn add_skin_blocks(
    nif: &mut NifFile,
    geo_id: usize,
    material_extra_id: usize,
    root_id: usize,
    shape: &ExtractedShape,
    skin: &ShapeSkin,
) {
    let mut attach = IndexMap::new();
    attach.insert("Name".to_string(), NifValue::String("SkinBMP".to_string()));
    attach.insert("Num Bones".to_string(), NifValue::UInt(skin.bones.len() as u64));
    attach.insert(
        "Bones".to_string(),
        NifValue::Array(skin.bones.iter().cloned().map(NifValue::String).collect()),
    );
    let attach_id = nif.add_block("SkinAttach", Some(attach));

    let bone_list = skin
        .binds
        .iter()
        .enumerate()
        .map(|(bone, bind)| {
            let points: Vec<[f32; 3]> = shape
                .positions
                .iter()
                .zip(&skin.influences)
                .filter(|(_, influences)| influences.iter().any(|(b, w)| *b == bone && *w > 0.0))
                .map(|(p, _)| {
                    std::array::from_fn(|r| {
                        (bind[r][3] + (0..3).map(|c| bind[r][c] * p[c] as f64).sum::<f64>()) as f32
                    })
                })
                .collect();
            let mut entry = NifBlock::new(0, "BSSkin::BoneData");
            entry.set_field("Bounding Sphere", bounding_sphere_value(&points));
            set_local(&mut entry, bind);
            entry.set_field("Scale", NifValue::Float(1.0));
            NifValue::Struct(entry.fields)
        })
        .collect::<Vec<_>>();
    let mut data = IndexMap::new();
    data.insert("Num Bones".to_string(), NifValue::UInt(bone_list.len() as u64));
    data.insert("Bone List".to_string(), NifValue::Array(bone_list));
    let data_id = nif.add_block("BSSkin::BoneData", Some(data));

    let mut instance = IndexMap::new();
    instance.insert("Skeleton Root".to_string(), NifValue::Ref(root_id as i32));
    instance.insert("Data".to_string(), NifValue::Ref(data_id as i32));
    instance.insert("Num Bones".to_string(), NifValue::UInt(skin.bones.len() as u64));
    instance.insert("Bones".to_string(), NifValue::Array(vec![NifValue::Ref(-1); skin.bones.len()]));
    instance.insert("Num Scales".to_string(), NifValue::UInt(0));
    instance.insert("Scales".to_string(), NifValue::Array(Vec::new()));
    let instance_id = nif.add_block("BSSkin::Instance", Some(instance));

    let geo = &mut nif.blocks[geo_id];
    geo.set_field("Skin", NifValue::Ref(instance_id as i32));
    geo.set_field("Num Extra Data List", NifValue::UInt(2));
    geo.set_field(
        "Extra Data List",
        NifValue::Array(vec![NifValue::Ref(material_extra_id as i32), NifValue::Ref(attach_id as i32)]),
    );
}

/// Both `geometries/*.mesh` path components are opaque identifiers the engine never validates, so content-hashing
/// the `.mesh` bytes gives free dedup. `disambiguator` is the output shape's index, so byte-identical shapes (two
/// unit cubes) still land at distinct paths.
fn mesh_path_from_bytes(mesh_bytes: &[u8], disambiguator: usize) -> (String, String) {
    (
        hash20(mesh_bytes, disambiguator as u64),
        hash20(mesh_bytes, (disambiguator as u64) ^ 0x9E37_79B9_7F4A_7C15),
    )
}

fn hash20(data: &[u8], salt: u64) -> String {
    let a = hash64(data, salt);
    let b = hash64(data, salt.wrapping_add(1));
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&a.to_be_bytes());
    bytes[8..].copy_from_slice(&b.to_be_bytes());
    bytes[..10].iter().map(|b| format!("{b:02x}")).collect()
}

fn hash64(data: &[u8], salt: u64) -> u64 {
    let mut hasher = DefaultHasher::new();
    data.hash(&mut hasher);
    salt.hash(&mut hasher);
    hasher.finish()
}

fn build_mesh_bytes(shape: &ExtractedShape) -> Vec<u8> {
    let num_verts = shape.positions.len() as u32;
    let indices: Vec<u16> = shape
        .triangles
        .iter()
        .flat_map(|t| [t[0] as u16, t[1] as u16, t[2] as u16])
        .collect();

    let mut max_abs = 0f32;
    for p in &shape.positions {
        for &c in p {
            max_abs = max_abs.max(c.abs());
        }
    }
    let scale = next_pow2_ge(max_abs);

    let mut out = Vec::new();
    out.extend_from_slice(&2u32.to_le_bytes()); // Version
    out.extend_from_slice(&(indices.len() as u32).to_le_bytes()); // Indices Size
    for idx in &indices {
        out.extend_from_slice(&idx.to_le_bytes());
    }
    // Vanilla stores the mesh's own max influence count (1-8 seen), not a fixed stride.
    let weights_per_vertex = shape
        .skin
        .as_ref()
        .map_or(0, |skin| skin.influences.iter().map(Vec::len).max().unwrap_or(0));
    out.extend_from_slice(&scale.to_le_bytes()); // Scale
    out.extend_from_slice(&(weights_per_vertex as u32).to_le_bytes());
    out.extend_from_slice(&num_verts.to_le_bytes()); // Num Verts
    for p in &shape.positions {
        out.extend_from_slice(&encode_snorm16(p[0], scale).to_le_bytes());
        out.extend_from_slice(&encode_snorm16(p[1], scale).to_le_bytes());
        out.extend_from_slice(&encode_snorm16(p[2], scale).to_le_bytes());
    }

    out.extend_from_slice(&num_verts.to_le_bytes());
    for uv in &shape.uvs {
        out.extend_from_slice(&f32_to_half_bits(uv[0]).to_le_bytes());
        out.extend_from_slice(&f32_to_half_bits(uv[1]).to_le_bytes());
    }

    // UV set 2: zero count, not omitted.
    out.extend_from_slice(&0u32.to_le_bytes());

    if shape.has_vertex_colors {
        out.extend_from_slice(&num_verts.to_le_bytes());
        for c in &shape.vertex_colors {
            out.extend_from_slice(&[c[2], c[1], c[0], c[3]]);
        }
    } else {
        out.extend_from_slice(&0u32.to_le_bytes());
    }

    // Normals: DEC3N, w = 1 uniformly.
    out.extend_from_slice(&num_verts.to_le_bytes());
    for n in &shape.normals {
        out.extend_from_slice(&encode_dec3n(*n, 1).to_le_bytes());
    }

    // Tangents: DEC3N, w carries the per-vertex bitangent sign.
    out.extend_from_slice(&num_verts.to_le_bytes());
    for i in 0..shape.positions.len() {
        let w = if bitangent_sign_negative(shape.normals[i], shape.tangents[i], shape.bitangents[i])
        {
            3
        } else {
            0
        };
        out.extend_from_slice(&encode_dec3n(shape.tangents[i], w).to_le_bytes());
    }

    out.extend_from_slice(&(num_verts * weights_per_vertex as u32).to_le_bytes()); // Num Weights
    if let Some(skin) = &shape.skin {
        // Vertex-major (u16 bone, unorm16 weight) pairs; the weights sum to exactly 65535.
        for influences in &skin.influences {
            let mut quantized: Vec<(u16, u16)> = influences
                .iter()
                .map(|&(bone, weight)| (bone as u16, (weight * 65535.0).round() as u16))
                .collect();
            let sum: i32 = quantized.iter().map(|(_, w)| *w as i32).sum();
            if let Some(first) = quantized.first_mut() {
                first.1 = (first.1 as i32 + 65535 - sum) as u16;
            }
            quantized.resize(weights_per_vertex, (0, 0));
            for (bone, weight) in quantized {
                out.extend_from_slice(&bone.to_le_bytes());
                out.extend_from_slice(&weight.to_le_bytes());
            }
        }
    }
    out.extend_from_slice(&0u32.to_le_bytes()); // Num LODs
    out.extend_from_slice(&0u32.to_le_bytes()); // Num Meshlets
    out.extend_from_slice(&0u32.to_le_bytes()); // Num Cull Data

    out
}

/// Reads fields 1-6 of the `.mesh` header (`Version`, `Indices Size`, `Scale`, `Weights Per Vertex`, `Num Verts`),
/// skipping the index buffer in between; round-trip verification of `build_mesh_bytes` output.
pub fn parse_mesh_header(bytes: &[u8]) -> Result<(u32, u32, f32, u32, u32), String> {
    let mut cur = 0usize;
    let read_u32 = |cur: &mut usize| -> Result<u32, String> {
        let end = *cur + 4;
        let slice = bytes
            .get(*cur..end)
            .ok_or_else(|| "mesh: truncated header".to_string())?;
        *cur = end;
        Ok(u32::from_le_bytes(slice.try_into().unwrap()))
    };

    let version = read_u32(&mut cur)?;
    let indices_size = read_u32(&mut cur)?;
    cur = cur
        .checked_add(indices_size as usize * 2)
        .ok_or_else(|| "mesh: index count overflow".to_string())?;
    let scale = f32::from_bits(read_u32(&mut cur)?);
    let weights_per_vertex = read_u32(&mut cur)?;
    let num_verts = read_u32(&mut cur)?;

    Ok((version, indices_size, scale, weights_per_vertex, num_verts))
}

fn next_pow2_ge(x: f32) -> f32 {
    if !(x > 0.0) || !x.is_finite() {
        return 1.0;
    }
    let mut p = 1.0f32;
    while p < x {
        p *= 2.0;
    }
    p
}

/// Encode: `clamp(v/Scale, -1, 1)` then `round(x*32767)` for `x >= 0`, `round(x*32768)` for `x < 0`: the asymmetric
/// snorm rule vanilla uses (`sf_mesh.rs` reads with the symmetric `/32767.0`).
fn encode_snorm16(v: f32, scale: f32) -> i16 {
    let x = (v / scale).clamp(-1.0, 1.0);
    if x >= 0.0 {
        (x * 32767.0).round() as i16
    } else {
        (x * 32768.0).round() as i16
    }
}

#[cfg(test)]
fn decode_snorm16(q: i16, scale: f32) -> f32 {
    if q < 0 {
        (q as f32 / 32768.0) * scale
    } else {
        (q as f32 / 32767.0) * scale
    }
}

/// DEC3N 10:10:10:2 pack, `/511.5` basis (`sf_mesh.rs` reads with `/511.0`).
fn encode_dec3n(v: [f32; 3], w: u32) -> u32 {
    let channel = |c: f32| -> u32 { (((c.clamp(-1.0, 1.0) + 1.0) * 511.5).round() as u32) & 0x3FF };
    let x = channel(v[0]);
    let y = channel(v[1]);
    let z = channel(v[2]);
    x | (y << 10) | (z << 20) | ((w & 0x3) << 30)
}

fn bitangent_sign_negative(normal: [f32; 3], tangent: [f32; 3], bitangent: [f32; 3]) -> bool {
    let cross = [
        normal[1] * tangent[2] - normal[2] * tangent[1],
        normal[2] * tangent[0] - normal[0] * tangent[2],
        normal[0] * tangent[1] - normal[1] * tangent[0],
    ];
    let dot = cross[0] * bitangent[0] + cross[1] * bitangent[1] + cross[2] * bitangent[2];
    dot < 0.0
}

fn f32_to_half_bits(f: f32) -> u16 {
    let bits = f.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let mant = bits & 0x007F_FFFF;

    if exp == 0xFF {
        let mant_h = if mant != 0 { 0x200 } else { 0 };
        return sign | 0x7C00 | mant_h;
    }

    let unbiased = exp - 127;
    if unbiased > 15 {
        return sign | 0x7C00;
    }
    if unbiased < -24 {
        return sign;
    }
    if unbiased < -14 {
        let shift = (-unbiased - 14) as u32;
        let mant_full = mant | 0x0080_0000;
        let shift_amt = 13 + shift;
        if shift_amt >= 32 {
            return sign;
        }
        let half_round = 1u32 << (shift_amt - 1);
        let m = (mant_full + half_round) >> shift_amt;
        return sign | (m as u16 & 0x3FF);
    }

    let exp_h = (unbiased + 15) as u16;
    let round_bit = 1u32 << 12;
    let rem = mant & 0x1FFF;
    let lsb = (mant >> 13) & 1;
    let mut mant_h = (mant >> 13) as u16;
    if rem > round_bit || (rem == round_bit && lsb == 1) {
        mant_h += 1;
        if mant_h == 0x400 {
            return sign | ((exp_h + 1) << 10);
        }
    }
    sign | (exp_h << 10) | mant_h
}

fn aabb_collision_prim(shapes: &[ExtractedShape]) -> CollisionPrim {
    const MIN_EXTENT: f32 = 0.01;

    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for shape in shapes {
        for p in &shape.positions {
            let world = [
                p[0] + shape.translation[0],
                p[1] + shape.translation[1],
                p[2] + shape.translation[2],
            ];
            for k in 0..3 {
                if world[k] < min[k] {
                    min[k] = world[k];
                }
                if world[k] > max[k] {
                    max[k] = world[k];
                }
            }
        }
    }
    if !min[0].is_finite() {
        min = [0.0; 3];
        max = [0.0; 3];
    }

    let mut half_extents = [
        (max[0] - min[0]) * 0.5,
        (max[1] - min[1]) * 0.5,
        (max[2] - min[2]) * 0.5,
    ];
    for extent in half_extents.iter_mut() {
        if *extent < MIN_EXTENT {
            *extent = MIN_EXTENT;
        }
    }
    let center = [
        (min[0] + max[0]) * 0.5,
        (min[1] + max[1]) * 0.5,
        (min[2] + max[2]) * 0.5,
    ];

    CollisionPrim::Box {
        center,
        half_extents,
        rotation: [0.0, 0.0, 0.0, 1.0],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weapon_connect_points_follow_their_node() {
        let mut nif = NifFile::new("fo4");
        nif.blocks[0].set_field("Name", NifValue::String("Dummy".into()));
        let mag = nif.add_block("NiNode", None);
        nif.blocks[mag].set_field("Name", NifValue::String("WeaponMagazine".into()));
        nif.blocks[mag].set_field("Translation", NifValue::Vec3([0.0, 10.0, 0.0]));
        nif.blocks[0].set_field("Children", NifValue::Array(vec![NifValue::Ref(mag as i32)]));
        nif.blocks[0].set_field("Num Children", NifValue::UInt(1));
        let row = |parent: &str, name: &str, t: [f32; 3]| {
            let mut f = IndexMap::new();
            f.insert("Parent".into(), NifValue::String(parent.into()));
            f.insert("Name".into(), NifValue::String(name.into()));
            f.insert("Rotation".into(), NifValue::Quaternion([1.0, 0.0, 0.0, 0.0]));
            f.insert("Translation".into(), NifValue::Vec3(t));
            f.insert("Scale".into(), NifValue::Float(1.0));
            NifValue::Struct(f)
        };
        let cpa = nif.add_block("BSConnectPoint::Parents", None);
        nif.blocks[cpa].set_field("Connect Points", NifValue::Array(vec![row("WeaponMagazine", "P-Mag", [0.0, 1.0, 0.0]), row("", "P-Barrel", [0.0, 20.0, 0.0])]));

        let out = convert_fo4_weapon_nif_to_starfield(&nif, &nif, &|_| String::new(), "Magazine01").unwrap();
        let out = NifFile::from_bytes(&out.nif_bytes, None).unwrap();
        let cpa = out.blocks.iter().find(|b| b.type_name == "BSConnectPoint::Parents").expect("CPA written");
        let Some(NifValue::Array(rows)) = cpa.get_field("Connect Points") else { panic!("rows") };
        let read = |r: &NifValue| {
            let NifValue::Struct(f) = r else { panic!() };
            let (Some(NifValue::String(p)), Some(t)) = (f.get("Parent"), f.get("Translation").and_then(crate::operations::access::vec3)) else { panic!("{f:?}") };
            (p.trim_end_matches('\0').to_string(), t)
        };
        let (parent, t) = read(&rows[0]);
        assert_eq!(parent, "Magazine01");
        assert!((t[1] - f64::from(FO4_TO_SF_SPATIAL)).abs() < 1e-6, "{t:?}");
        let (parent, t) = read(&rows[1]);
        assert_eq!(parent, "Body");
        assert!((t[1] - f64::from(20.0 * FO4_TO_SF_SPATIAL)).abs() < 1e-6, "{t:?}");

        // A part keeps its `P-ProjectileNode` point; a base with a `ProjectileNode` keeps only the node, as vanilla bases
        // do.
        let cpa = nif.blocks.iter().position(|b| b.type_name == "BSConnectPoint::Parents").unwrap();
        nif.blocks[cpa].set_field("Connect Points", NifValue::Array(vec![row("", "P-ProjectileNode", [0.0, 20.0, 0.0]), row("", "P-Barrel", [0.0, 20.0, 0.0])]));
        let names = |nif: &NifFile| {
            let out = NifFile::from_bytes(&convert_fo4_weapon_nif_to_starfield(nif, nif, &|_| String::new(), "Magazine").unwrap().nif_bytes, None).unwrap();
            let cpa = out.blocks.iter().find(|b| b.type_name == "BSConnectPoint::Parents").expect("CPA written");
            let Some(NifValue::Array(rows)) = cpa.get_field("Connect Points") else { panic!("rows") };
            let points: Vec<String> = rows.iter().filter_map(|r| if let NifValue::Struct(f) = r { string_field_value(f.get("Name")) } else { None }).collect();
            let nodes = out.blocks.iter().filter(|b| string_field(b, "Name").as_deref() == Some(PROJECTILE_NODE)).count();
            (points, nodes)
        };
        assert_eq!(names(&nif), (vec!["P-ProjectileNode".to_string(), "P-Barrel".to_string()], 0));
        let node = nif.add_block("NiNode", None);
        nif.blocks[node].set_field("Name", NifValue::String(PROJECTILE_NODE.into()));
        nif.blocks[0].set_field("Children", NifValue::Array(vec![NifValue::Ref(mag as i32), NifValue::Ref(node as i32)]));
        nif.blocks[0].set_field("Num Children", NifValue::UInt(2));
        assert_eq!(names(&nif), (vec!["P-Barrel".to_string()], 1));
    }

    fn string_field_value(v: Option<&NifValue>) -> Option<String> {
        match v? {
            NifValue::String(s) => Some(s.trim_end_matches('\0').to_string()),
            _ => None,
        }
    }
    use crate::model::NifValue;
    use regex::Regex;

    fn build_fo4_fixture() -> Vec<u8> {
        let mut nif = NifFile::new("fo4");

        let vertex = |x: f32, y: f32| -> NifValue {
            let mut fields = IndexMap::new();
            fields.insert("Vertex".to_string(), NifValue::Vec3([x, y, 0.0]));
            fields.insert("Bitangent X".to_string(), NifValue::Float(0.0));
            fields.insert("UV".to_string(), {
                let mut uv = IndexMap::new();
                uv.insert("u".to_string(), NifValue::Float((x / HAVOK_SCALE) as f64));
                uv.insert("v".to_string(), NifValue::Float((y / HAVOK_SCALE) as f64));
                NifValue::Struct(uv)
            });
            fields.insert("Normal".to_string(), NifValue::Vec3([0.0, 0.0, 1.0]));
            fields.insert("Bitangent Y".to_string(), NifValue::Float(1.0));
            fields.insert("Tangent".to_string(), NifValue::Vec3([1.0, 0.0, 0.0]));
            fields.insert("Bitangent Z".to_string(), NifValue::Float(0.0));
            NifValue::Struct(fields)
        };

        let vertex_data = NifValue::Array(vec![
            vertex(0.0, 0.0),
            vertex(HAVOK_SCALE, 0.0),
            vertex(0.0, HAVOK_SCALE),
        ]);
        let triangle = |a: i64, b: i64, c: i64| -> NifValue {
            let mut t = IndexMap::new();
            t.insert("v1".to_string(), NifValue::Int(a));
            t.insert("v2".to_string(), NifValue::Int(b));
            t.insert("v3".to_string(), NifValue::Int(c));
            NifValue::Struct(t)
        };

        let mut fields = IndexMap::new();
        fields.insert(
            "Name".to_string(),
            NifValue::String("TestShape".to_string()),
        );
        fields.insert("Flags".to_string(), NifValue::UInt(14));
        fields.insert("Translation".to_string(), NifValue::Vec3([0.0, 0.0, 0.0]));
        fields.insert("Rotation".to_string(), NifValue::Matrix33(IDENTITY_MAT3));
        fields.insert("Scale".to_string(), NifValue::Float(1.0));
        fields.insert("Collision Object".to_string(), NifValue::Ref(-1));
        fields.insert("Skin".to_string(), NifValue::Ref(-1));
        fields.insert("Shader Property".to_string(), NifValue::Ref(-1));
        fields.insert("Alpha Property".to_string(), NifValue::Ref(-1));
        // BSVertexDesc bits 44+ select which attributes are present via each field's `arg = "Vertex Desc >> 44"` schema
        // condition. Full-precision Vertex (0x400) + VF_VERTEX | VF_UVS | VF_NORMALS | VF_TANGENTS, so the fixture
        // round-trips exact float positions.
        const FULLPREC_VERTEX_DESC_FLAGS: i64 = 0x0001 | 0x0002 | 0x0008 | 0x0010 | 0x0400;
        fields.insert(
            "Vertex Desc".to_string(),
            NifValue::Int(FULLPREC_VERTEX_DESC_FLAGS << 44),
        );
        fields.insert("Num Triangles".to_string(), NifValue::UInt(1));
        fields.insert("Num Vertices".to_string(), NifValue::UInt(3));
        fields.insert("Data Size".to_string(), NifValue::UInt(1));
        fields.insert("Vertex Data".to_string(), vertex_data);
        fields.insert(
            "Triangles".to_string(),
            NifValue::Array(vec![triangle(0, 1, 2)]),
        );

        let shape_id = nif.add_block("BSTriShape", Some(fields));
        nif.blocks[0].set_field("Name", NifValue::String("TestRoot".to_string()));
        nif.blocks[0].set_field(
            "Children",
            NifValue::Array(vec![NifValue::Ref(shape_id as i32)]),
        );
        nif.blocks[0].set_field("Num Children", NifValue::UInt(1));

        nif.rebuild_header();
        nif.header.footer_roots = vec![0];
        nif.to_bytes().expect("fixture NIF serializes")
    }

    fn stub_mat_path(_shape: &NifBlock) -> String {
        "materials/test/testmat.mat".to_string()
    }

    #[test]
    fn nifs_without_render_geometry_keep_collision_or_name_their_class() {
        let mut marker = NifFile::new("fo4");
        let convert = |nif: &NifFile| convert_fo4_nif_to_starfield_parsed(nif, &stub_mat_path, CollisionMode::FromFo4Prims, None);
        assert_eq!(convert(&marker).err().unwrap(), format!("{NO_RENDER_GEOMETRY} (marker/empty)"));
        marker.add_block("NiPointLight", None);
        assert_eq!(no_geometry_class(&marker), "light");
        marker.add_block("NiCamera", None);
        assert_eq!(no_geometry_class(&marker), "camera");
        let mut fields = IndexMap::new();
        fields.insert("Num Vertices".to_string(), NifValue::UInt(13));
        marker.add_block("BSTriShape", Some(fields));
        assert_eq!(no_geometry_class(&marker), "particle/effect", "a shader-particle shape carries no vertex data");

        let verts = [[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [2.0, 0.0, 3.0], [0.0, 0.0, 3.0], [2.0, 1.0, 0.0], [2.0, 1.0, 3.0]];
        let blob = havok_native::api::fo4_compressed_mesh_collision_blob(&verts, &[[0, 1, 2], [0, 2, 3], [1, 4, 5], [1, 5, 2]], 0.5, 0.3, 1, 0.0, None).unwrap();
        let mut wall = NifFile::new("fo4");
        let id = wall.add_block("bhkPhysicsSystem", None);
        wall.blocks[id].set_field("Binary Data", crate::cloth::bytes_to_byte_array(&blob));
        let out = convert(&wall).expect("collision-only NIF converts");
        let written = NifFile::from_bytes(&out.nif_bytes, None).unwrap();
        assert!(written.blocks.iter().any(|b| b.type_name == "bhkPhysicsSystem"));
        assert!(!written.blocks.iter().any(|b| b.type_name == "BSGeometry"));
        assert!(out.mesh_files.is_empty());
    }

    #[test]
    fn light_and_connect_point_dummies_convert_without_geometry() {
        let mut glow = NifFile::new("fo4");
        let light = glow.add_block("NiPointLight", None);
        glow.blocks[light].set_field("Translation", NifValue::Vec3([0.0, 0.0, 10.0]));
        glow.blocks[light].set_field("Dimmer", NifValue::Float(0.5));
        glow.blocks[light].set_field("Specular Color", NifValue::Color3([50.0, 50.0, 50.0]));
        glow.blocks[0].set_field("Children", NifValue::Array(vec![NifValue::Ref(light as i32)]));
        glow.blocks[0].set_field("Num Children", NifValue::UInt(1));
        let glow = NifFile::from_bytes(&glow.to_bytes().unwrap(), None).unwrap();
        let out = convert_fo4_nif_to_starfield_parsed(&glow, &stub_mat_path, CollisionMode::FromFo4Prims, None).expect("a light NIF converts");
        let out = NifFile::from_bytes(&out.nif_bytes, None).unwrap();
        let light = out.blocks.iter().find(|b| b.type_name == "NiPointLight").expect("light written");
        assert!((value_f64(light.get_field("Dimmer")).unwrap() - 50.0).abs() < 1e-6);
        let radius = light.get_field("Specular Color").and_then(color3_value).unwrap()[0];
        assert!((radius - 50.0 * FO4_TO_SF_SPATIAL).abs() < 1e-5, "{radius}");
        assert!((vec3_value(light.get_field("Translation")).unwrap()[2] - 10.0 * FO4_TO_SF_SPATIAL).abs() < 1e-6);

        let mut dummy = NifFile::new("fo4");
        let mut row = IndexMap::new();
        row.insert("Parent".into(), NifValue::String(String::new()));
        row.insert("Name".into(), NifValue::String("P-Lamp".into()));
        row.insert("Rotation".into(), NifValue::Quaternion([1.0, 0.0, 0.0, 0.0]));
        row.insert("Translation".into(), NifValue::Vec3([0.0, 20.0, 0.0]));
        row.insert("Scale".into(), NifValue::Float(1.0));
        let cpa = dummy.add_block("BSConnectPoint::Parents", None);
        dummy.blocks[cpa].set_field("Connect Points", NifValue::Array(vec![NifValue::Struct(row)]));
        let cpt = dummy.add_block("BSConnectPoint::Children", None);
        dummy.blocks[cpt].set_field("Point Name", NifValue::Array(vec![NifValue::String("C-Lamp".into())]));
        let out = convert_fo4_nif_to_starfield_parsed(&dummy, &stub_mat_path, CollisionMode::FromFo4Prims, None).expect("a connect-point dummy converts");
        let out = NifFile::from_bytes(&out.nif_bytes, None).unwrap();
        let cpa = out.blocks.iter().find(|b| b.type_name == "BSConnectPoint::Parents").expect("CPA written");
        let Some(NifValue::Array(rows)) = cpa.get_field("Connect Points") else { panic!("rows") };
        let NifValue::Struct(f) = &rows[0] else { panic!() };
        assert!((vec3_value(f.get("Translation")).unwrap()[1] - 20.0 * FO4_TO_SF_SPATIAL).abs() < 1e-6);
        assert_eq!(crate::weapon_assembly::child_points(&out), ["C-Lamp"]);
        assert!(!out.blocks.iter().any(|b| b.type_name == "BSGeometry"));
    }

    #[test]
    fn parsed_conversion_preserves_bytes_and_collision_fallback_reporting() {
        let bytes = build_fo4_fixture();
        let mut nif = NifFile::from_bytes(&bytes, None).unwrap();
        for with_invalid_collision in [false, true] {
            if with_invalid_collision {
                let id = nif.add_block("bhkPhysicsSystem", None);
                nif.blocks[id].set_field("Binary Data", crate::cloth::bytes_to_byte_array(b"invalid"));
            }
            let bytes = nif.to_bytes().unwrap();
            let parsed = NifFile::from_bytes(&bytes, None).unwrap();
            for mode in [CollisionMode::None, CollisionMode::FromFo4Prims, CollisionMode::AabbFallback] {
                let from_bytes = convert_fo4_nif_to_starfield(&bytes, &stub_mat_path, mode).unwrap();
                let from_parsed = convert_fo4_nif_to_starfield_parsed(&parsed, &stub_mat_path, mode, None).unwrap();
                assert_eq!(from_bytes.nif_bytes, from_parsed.nif_bytes);
                assert_eq!(from_bytes.mesh_files, from_parsed.mesh_files);
                assert_eq!(from_bytes.collision_fallback, from_parsed.collision_fallback);
                assert_eq!(from_parsed.collision_fallback, mode == CollisionMode::AabbFallback
                    || (mode == CollisionMode::FromFo4Prims && with_invalid_collision));
            }
        }
    }

    #[test]
    fn mesh_path_matches_nif_reference_and_file_path() {
        let fo4_bytes = build_fo4_fixture();
        let out = convert_fo4_nif_to_starfield(&fo4_bytes, &stub_mat_path, CollisionMode::None)
            .expect("conversion succeeds");
        let nif_out = NifFile::from_bytes(&out.nif_bytes, None).expect("output NIF parses");

        let geometry = nif_out
            .blocks
            .iter()
            .find(|b| b.type_name == "BSGeometry")
            .expect("has BSGeometry");
        let Some(NifValue::Array(slots)) = geometry.get_field("Meshes") else {
            panic!("Meshes field missing");
        };
        let NifValue::Struct(slot0) = &slots[0] else {
            panic!("slot 0 not a struct");
        };
        let NifValue::Struct(mesh) = slot0.get("Mesh").expect("slot 0 has Mesh") else {
            panic!("Mesh not a struct");
        };
        let NifValue::String(mesh_path) = mesh.get("Mesh Path").expect("Mesh Path present") else {
            panic!("Mesh Path not a string");
        };

        let re = Regex::new(r"^[0-9a-f]{20}\\[0-9a-f]{20}$").unwrap();
        assert!(
            re.is_match(mesh_path),
            "unexpected mesh path form: {mesh_path}"
        );

        let expected_file_path =
            format!("geometries/{}/{}.mesh", &mesh_path[..20], &mesh_path[21..]);
        assert_eq!(out.mesh_files[0].0, expected_file_path);

        for slot in &slots[1..] {
            let NifValue::Struct(s) = slot else {
                panic!("LOD slot not a struct");
            };
            assert_eq!(s.get("Has Mesh").map(NifValue::as_i64), Some(0));
        }
    }

    #[test]
    fn material_id_crc_matches_independent_computation() {
        let fo4_bytes = build_fo4_fixture();
        let out = convert_fo4_nif_to_starfield(&fo4_bytes, &stub_mat_path, CollisionMode::None)
            .expect("conversion succeeds");
        let nif_out = NifFile::from_bytes(&out.nif_bytes, None).expect("output NIF parses");

        let geometry = nif_out
            .blocks
            .iter()
            .find(|b| b.type_name == "BSGeometry")
            .expect("has BSGeometry");
        let shader_ref = match geometry.get_field("Shader Property") {
            Some(NifValue::Ref(r)) => *r,
            _ => panic!("Shader Property missing"),
        };
        let shader = &nif_out.blocks[shader_ref as usize];
        let NifValue::String(mat_name) = shader.get_field("Name").expect("shader has Name") else {
            panic!("shader Name not a string");
        };
        assert_eq!(mat_name, "materials\\test\\testmat.mat");

        let extra_refs = match geometry.get_field("Extra Data List") {
            Some(NifValue::Array(items)) => items.clone(),
            _ => panic!("Extra Data List missing"),
        };
        let NifValue::Ref(extra_ref) = extra_refs[0] else {
            panic!("extra ref not a Ref");
        };
        let extra = &nif_out.blocks[extra_ref as usize];
        assert_eq!(extra.type_name, "NiIntegerExtraData");
        match extra.get_field("Name") {
            Some(NifValue::String(name)) => assert_eq!(name, "MaterialID"),
            other => panic!("expected NiIntegerExtraData Name string, got {other:?}"),
        }
        let stored_crc = extra
            .get_field("Integer Data")
            .map(NifValue::as_i64)
            .unwrap();

        // Independent computation: reflected CRC-32, poly 0xEDB88320, init 0, no final XOR, over the lowercased backslash
        // material path, so the test does not call the function under test.
        let expected = independent_crc32(b"materials\\test\\testmat.mat");
        assert_eq!(stored_crc as u32, expected);
        assert_eq!(
            expected,
            materials_native::cdb::bethesda_crc32(b"materials\\test\\testmat.mat")
        );
    }

    fn independent_crc32(data: &[u8]) -> u32 {
        let mut crc = 0u32;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        crc
    }

    #[test]
    fn positions_are_scaled_by_inverse_havok_scale() {
        let fo4_bytes = build_fo4_fixture();
        let out = convert_fo4_nif_to_starfield(&fo4_bytes, &stub_mat_path, CollisionMode::None)
            .expect("conversion succeeds");

        let mesh_bytes = &out.mesh_files[0].1;
        let (version, indices_size, scale, weights_per_vertex, num_verts) =
            parse_mesh_header(mesh_bytes).expect("mesh header parses");
        assert_eq!(version, 2);
        assert_eq!(indices_size, 3);
        assert_eq!(weights_per_vertex, 0);
        assert_eq!(num_verts, 3);

        // The second vertex (FO4 X = HAVOK_SCALE) lands at exactly (1.0, 0.0, 0.0): scaled by FO4_TO_SF_SPATIAL once.
        let header_len = 4 + 4 + (indices_size as usize) * 2 + 4 + 4 + 4;
        let mut cur = header_len + 3 * 2; // skip vertex 0's 3 i16 components (6 bytes)
        let read_i16 = |bytes: &[u8], cur: &mut usize| -> i16 {
            let v = i16::from_le_bytes(bytes[*cur..*cur + 2].try_into().unwrap());
            *cur += 2;
            v
        };
        let qx = read_i16(mesh_bytes, &mut cur);
        let qy = read_i16(mesh_bytes, &mut cur);
        let qz = read_i16(mesh_bytes, &mut cur);
        let x = decode_snorm16(qx, scale);
        let y = decode_snorm16(qy, scale);
        let z = decode_snorm16(qz, scale);
        assert!((x - 1.0).abs() < 1e-4, "expected x == 1.0, got {x}");
        assert!(y.abs() < 1e-4, "expected y == 0.0, got {y}");
        assert!(z.abs() < 1e-4, "expected z == 0.0, got {z}");
    }

    #[test]
    fn vertex_colors_swizzle_rgba_to_bgra() {
        let shape = ExtractedShape {
            name: "Colored".to_string(),
            translation: [0.0, 0.0, 0.0],
            rotation: IDENTITY_MAT3,
            scale: 1.0,
            positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            tangents: vec![[1.0, 0.0, 0.0]; 3],
            bitangents: vec![[0.0, 1.0, 0.0]; 3],
            uvs: vec![[0.0, 0.0]; 3],
            vertex_colors: vec![[10, 20, 30, 40]; 3],
            has_vertex_colors: true,
            triangles: vec![[0, 1, 2]],
            source_block: &NifBlock::new(0, "BSTriShape"),
            skin: None,
        };
        let mesh_bytes = build_mesh_bytes(&shape);
        let (_v, indices_size, _s, _w, num_verts) = parse_mesh_header(&mesh_bytes).unwrap();

        let header_len = 4 + 4 + (indices_size as usize) * 2 + 4 + 4 + 4;
        let positions_len = num_verts as usize * 3 * 2;
        let mut cur = header_len + positions_len;
        let num_uv1 = u32::from_le_bytes(mesh_bytes[cur..cur + 4].try_into().unwrap()) as usize;
        cur += 4 + num_uv1 * 4; // HalfTexCoord = 2 x f16
        let num_uv2 = u32::from_le_bytes(mesh_bytes[cur..cur + 4].try_into().unwrap()) as usize;
        assert_eq!(num_uv2, 0);
        cur += 4;
        let num_colors = u32::from_le_bytes(mesh_bytes[cur..cur + 4].try_into().unwrap()) as usize;
        assert_eq!(num_colors, 3);
        cur += 4;
        let first_color = &mesh_bytes[cur..cur + 4];
        assert_eq!(first_color, &[30, 20, 10, 40]); // BGRA
    }

    #[test]
    fn split_oversized_keeps_every_batch_within_the_limit() {
        // Two disjoint triangles sharing no vertices: 6 unique vertices. With max_verts = 4 the second cannot fit in the
        // first batch (4 + 3 > 4), which exercises the split path without a 65536-vertex fixture.
        let shape = ExtractedShape {
            name: "Split".to_string(),
            translation: [0.0, 0.0, 0.0],
            rotation: IDENTITY_MAT3,
            scale: 1.0,
            positions: (0..6).map(|i| [i as f32, 0.0, 0.0]).collect(),
            normals: vec![[0.0, 0.0, 1.0]; 6],
            tangents: vec![[1.0, 0.0, 0.0]; 6],
            bitangents: vec![[0.0, 1.0, 0.0]; 6],
            uvs: vec![[0.0, 0.0]; 6],
            vertex_colors: vec![[255, 255, 255, 255]; 6],
            has_vertex_colors: false,
            triangles: vec![[0, 1, 2], [3, 4, 5]],
            source_block: &NifBlock::new(0, "BSTriShape"),
            skin: None,
        };

        let parts = split_oversized(shape, 4);
        assert_eq!(parts.len(), 2, "expected two batches");
        for part in &parts {
            assert!(part.positions.len() <= 4);
            assert_eq!(part.positions.len(), part.normals.len());
            assert_eq!(part.positions.len(), part.uvs.len());
        }
        let total_verts: usize = parts.iter().map(|p| p.positions.len()).sum();
        assert_eq!(
            total_verts, 6,
            "no vertices lost or duplicated across batches"
        );
        let total_tris: usize = parts.iter().map(|p| p.triangles.len()).sum();
        assert_eq!(total_tris, 2);
    }

    #[test]
    fn winding_is_carried_1to1_not_flipped() {
        let fo4_bytes = build_fo4_fixture();
        let out = convert_fo4_nif_to_starfield(&fo4_bytes, &stub_mat_path, CollisionMode::None)
            .expect("conversion succeeds");
        let mesh_bytes = &out.mesh_files[0].1;

        let indices_size = u32::from_le_bytes(mesh_bytes[4..8].try_into().unwrap()) as usize;
        let mut indices = Vec::with_capacity(indices_size);
        for i in 0..indices_size {
            let off = 8 + i * 2;
            indices.push(u16::from_le_bytes(
                mesh_bytes[off..off + 2].try_into().unwrap(),
            ));
        }
        // Fixture triangle is authored as (0, 1, 2): carry 1:1, no [t0, t2, t1] flip.
        assert_eq!(indices, vec![0, 1, 2]);
    }

    fn named_node(nif: &mut NifFile, name: &str, translation: [f32; 3]) -> usize {
        let id = nif.add_block("NiNode", None);
        nif.blocks[id].set_field("Name", NifValue::String(name.into()));
        nif.blocks[id].set_field("Translation", NifValue::Vec3(translation));
        id
    }

    fn adopt(nif: &mut NifFile, parent: usize, child: usize) {
        let mut children = value_array(nif.blocks[parent].get_field("Children")).to_vec();
        children.push(NifValue::Ref(child as i32));
        nif.blocks[parent].set_field("Num Children", NifValue::UInt(children.len() as u64));
        nif.blocks[parent].set_field("Children", NifValue::Array(children));
    }

    /// FO4 leg chain (FO4 units) + a Starfield rig whose joints sit elsewhere (metres), and a
    /// three-vertex FO4 shape skinned to LLeg_Thigh, LLeg_Calf and the unmapped LLeg_Calf_skin.
    fn skinned_fixture() -> (NifFile, SfHumanRig, havok_native::starfield_anim::rig::RigData) {
        let h = HAVOK_SCALE;
        let chain: [(&str, [f32; 3]); 7] = [
            ("Root", [0.0, 0.0, 0.0]),
            ("COM", [0.0, 0.0, 69.0]),
            ("Pelvis", [0.0, 0.0, 70.0]),
            ("LLeg_Thigh", [-7.0, 0.0, 68.0]),
            ("LLeg_Calf", [-10.0, 0.0, 37.0]),
            ("LLeg_Foot", [-12.0, 0.0, 6.0]),
            ("LLeg_Toe1", [-14.0, 5.0, 0.0]),
        ];
        let mut skeleton = NifFile::new("fo4");
        let mut parent = 0;
        let mut previous = [0.0f32; 3];
        let mut calf = 0;
        for (name, world) in chain {
            let local = [world[0] - previous[0], world[1] - previous[1], world[2] - previous[2]];
            let id = named_node(&mut skeleton, name, local);
            adopt(&mut skeleton, parent, id);
            if name == "LLeg_Calf" {
                calf = id;
            }
            parent = id;
            previous = world;
        }
        let calf_skin = named_node(&mut skeleton, "LLeg_Calf_skin", [0.0, 0.0, -10.0]);
        adopt(&mut skeleton, calf, calf_skin);

        let sf: [(&str, i32, [f32; 3]); 7] = [
            ("Root", -1, [0.0, 0.0, 0.0]),
            ("COM", 0, [0.0, 0.0, 1.0]),
            ("C_Hips", 1, [0.0, 0.0, 1.05]),
            ("L_Thigh", 2, [-0.1, 0.0, 0.95]),
            ("L_Calf", 3, [-0.15, -0.02, 0.5]),
            ("L_Foot", 4, [-0.17, 0.0, 0.1]),
            ("L_Toe", 5, [-0.2, 0.07, 0.0]),
        ];
        let mut rig = havok_native::starfield_anim::rig::RigData::default();
        for (name, parent, world) in sf {
            let base = if parent >= 0 { sf[parent as usize].2 } else { [0.0; 3] };
            rig.bone_names.push(name.into());
            rig.parent_indices.push(parent);
            rig.reference_pose.push(havok_native::starfield_anim::rig::RigTransform {
                translation: [world[0] - base[0], world[1] - base[1], world[2] - base[2]],
                rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
                scale: [1.0; 3],
            });
        }
        let skin_rig = SfHumanRig::from_parts(&rig, &skeleton).unwrap();

        let mut nif = NifFile::new("fo4");
        let bones = [
            ("LLeg_Thigh", [-7.0, 0.0, 68.0f32]),
            ("LLeg_Calf", [-10.0, 0.0, 37.0]),
            ("LLeg_Calf_skin", [-10.0, 0.0, 27.0]),
        ];
        let mut bone_refs = Vec::new();
        let mut binds = Vec::new();
        for (name, world) in bones {
            let id = named_node(&mut nif, name, world);
            adopt(&mut nif, 0, id);
            bone_refs.push(NifValue::Ref(id as i32));
            let mut bind = IndexMap::new();
            bind.insert("Rotation".into(), NifValue::Matrix33(IDENTITY_MAT3));
            bind.insert("Translation".into(), NifValue::Vec3(world.map(|v| -v)));
            bind.insert("Scale".into(), NifValue::Float(1.0));
            binds.push(NifValue::Struct(bind));
        }
        let mut data = IndexMap::new();
        data.insert("Num Bones".into(), NifValue::UInt(3));
        data.insert("Bone List".into(), NifValue::Array(binds));
        let data_id = nif.add_block("BSSkin::BoneData", Some(data));
        let mut instance = IndexMap::new();
        instance.insert("Skeleton Root".into(), NifValue::Ref(0));
        instance.insert("Data".into(), NifValue::Ref(data_id as i32));
        instance.insert("Num Bones".into(), NifValue::UInt(3));
        instance.insert("Bones".into(), NifValue::Array(bone_refs));
        let instance_id = nif.add_block("BSSkin::Instance", Some(instance));

        let vertex = |p: [f32; 3], weights: [f64; 2], indices: [u64; 2]| {
            let mut fields = IndexMap::new();
            fields.insert("Vertex".into(), NifValue::Vec3(p));
            fields.insert("Normal".into(), NifValue::Vec3([0.0, 1.0, 0.0]));
            fields.insert("Tangent".into(), NifValue::Vec3([1.0, 0.0, 0.0]));
            fields.insert(
                "Bone Weights".into(),
                NifValue::Array(weights.into_iter().map(NifValue::Float).collect()),
            );
            fields.insert(
                "Bone Indices".into(),
                NifValue::Array(indices.into_iter().map(NifValue::UInt).collect()),
            );
            NifValue::Struct(fields)
        };
        let mut shape = IndexMap::new();
        shape.insert("Name".into(), NifValue::String("Legs".into()));
        shape.insert("Translation".into(), NifValue::Vec3([0.0, 0.0, 50.0]));
        shape.insert("Skin".into(), NifValue::Ref(instance_id as i32));
        shape.insert(
            "Vertex Data".into(),
            NifValue::Array(vec![
                vertex([-7.0, 0.0, 68.0], [1.0, 0.0], [0, 0]),
                vertex([-9.0, 0.0, 50.0], [0.5, 0.5], [0, 1]),
                vertex([-10.0, 0.0, 30.0], [0.7, 0.3], [2, 1]),
            ]),
        );
        let mut triangle = IndexMap::new();
        for (key, value) in [("v1", 0), ("v2", 1), ("v3", 2)] {
            triangle.insert(key.to_string(), NifValue::Int(value));
        }
        shape.insert("Triangles".into(), NifValue::Array(vec![NifValue::Struct(triangle)]));
        let shape_id = nif.add_block("BSTriShape", Some(shape));
        adopt(&mut nif, 0, shape_id);
        nif.header.footer_roots = vec![0];
        let _ = h;
        (nif, skin_rig, rig)
    }

    fn block_field_names(block: &NifBlock) -> Vec<String> {
        block.fields.keys().cloned().collect()
    }

    fn first_bone_entry_field_names(block: &NifBlock) -> Vec<String> {
        match value_array(block.get_field("Bone List")).first() {
            Some(NifValue::Struct(fields)) => fields.keys().cloned().collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn skinned_shape_reads_back_with_normalised_weights_on_rig_bones() {
        let (nif, skin_rig, rig) = skinned_fixture();
        let out = convert_fo4_nif_to_starfield_parsed(&nif, &stub_mat_path, CollisionMode::None, Some(&skin_rig))
            .unwrap();
        let sf = NifFile::from_bytes(&out.nif_bytes, None).unwrap();
        let geo = sf.blocks.iter().find(|b| b.type_name == "BSGeometry").unwrap();
        let Some(NifValue::Ref(instance)) = geo.get_field("Skin") else {
            panic!("no skin ref");
        };
        let instance = &sf.blocks[*instance as usize];
        let names = crate::sf_skin::source_bone_names(&sf, geo, instance, None).unwrap();
        assert!(names.iter().all(|n| rig.bone_names.contains(n)), "{names:?}");
        assert_eq!(names, ["L_Thigh", "L_Calf"]);

        let mesh = crate::sf_mesh::parse_sf_mesh(&out.mesh_files[0].1).unwrap();
        let influences = mesh.bone_influences.unwrap();
        for vertex in &influences {
            let sum: f32 = vertex.slots.iter().map(|(_, w)| w).sum();
            assert!((sum - 1.0).abs() < 1e-6, "{sum}");
            assert!(vertex.slots.iter().all(|(bone, _)| *bone < names.len()));
        }
        // LLeg_Calf_skin (0.7) re-parents onto L_Calf with LLeg_Calf (0.3).
        assert_eq!(influences[2].slots, vec![(1, 1.0)]);

        // The vertex on the FO4 thigh joint lands on the SF thigh joint, ignoring the shape
        // translation the FO4 skinning ignores too.
        let thigh = mesh.positions[0];
        assert!((thigh[0] + 0.1).abs() < 1e-3 && thigh[1].abs() < 1e-3 && (thigh[2] - 0.95).abs() < 1e-3, "{thigh:?}");

        let data = match instance.get_field("Data") {
            Some(NifValue::Ref(id)) => &sf.blocks[*id as usize],
            _ => panic!(),
        };
        let NifValue::Struct(calf) = &value_array(data.get_field("Bone List"))[1] else {
            panic!()
        };
        let mut block = NifBlock::new(0, "NiNode");
        block.fields = calf.clone();
        let bind = crate::skeleton_repose::local_of(&block);
        let origin: Vec<f64> = (0..3)
            .map(|r| bind[r][3] + bind[r][0] * -0.15 + bind[r][1] * -0.02 + bind[r][2] * 0.5)
            .collect();
        assert!(origin.iter().all(|v| v.abs() < 1e-6), "{origin:?}");

        let attach = sf.blocks.iter().find(|b| b.type_name == "SkinAttach").unwrap();
        assert_eq!(block_field_names(attach), ["Name", "Num Bones", "Bones"]);
        assert_eq!(
            block_field_names(instance),
            ["Skeleton Root", "Data", "Num Bones", "Bones", "Num Scales", "Scales"]
        );
        assert_eq!(block_field_names(data), ["Num Bones", "Bone List"]);
        assert_eq!(
            first_bone_entry_field_names(data),
            ["Bounding Sphere", "Rotation", "Translation", "Scale"]
        );
    }

    #[test]
    fn creature_rig_skins_onto_its_own_bone_names_without_rebind() {
        let (nif, _, _) = skinned_fixture();
        let bones: [(&str, i32, [f32; 3]); 4] = [
            ("Root", -1, [0.0, 0.0, 0.0]),
            ("LLeg_Thigh", 0, [-7.0, 0.0, 68.0]),
            ("LLeg_Calf", 1, [-10.0, 0.0, 37.0]),
            ("LLeg_Calf_skin", 2, [-10.0, 0.0, 27.0]),
        ];
        let mut rig = havok_native::starfield_anim::rig::RigData::default();
        for (name, parent, world) in bones {
            let base = if parent >= 0 { bones[parent as usize].2 } else { [0.0; 3] };
            rig.bone_names.push(name.into());
            rig.parent_indices.push(parent);
            rig.reference_pose.push(havok_native::starfield_anim::rig::RigTransform {
                translation: [0, 1, 2].map(|i| (world[i] - base[i]) / HAVOK_SCALE),
                rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
                scale: [1.0; 3],
            });
        }
        let skin_rig = SfHumanRig::creature(&rig);
        let out = convert_fo4_nif_to_starfield_parsed(&nif, &stub_mat_path, CollisionMode::None, Some(&skin_rig))
            .unwrap();
        let sf = NifFile::from_bytes(&out.nif_bytes, None).unwrap();
        assert_eq!(rig_names_of(&sf, 0), ["LLeg_Thigh", "LLeg_Calf", "LLeg_Calf_skin"]);
        let mesh = crate::sf_mesh::parse_sf_mesh(&out.mesh_files[0].1).unwrap();
        for (got, fo4) in mesh.positions.iter().zip([[-7.0, 0.0, 68.0f32], [-9.0, 0.0, 50.0], [-10.0, 0.0, 30.0]]) {
            assert!(distance(*got, fo4.map(|v| v / HAVOK_SCALE)) < 1e-4, "{got:?} vs {fo4:?}");
        }
        let slots = &mesh.bone_influences.unwrap()[2].slots;
        assert_eq!(slots.iter().map(|s| s.0).collect::<Vec<_>>(), [2, 1]);
        assert!((slots[0].1 - 0.7).abs() < 1e-4, "{slots:?}");
    }

    fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
        ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
    }

    fn rig_names_of(sf: &NifFile, geometry_index: usize) -> Vec<String> {
        let geo = sf.blocks.iter().filter(|b| b.type_name == "BSGeometry").nth(geometry_index).unwrap();
        let Some(NifValue::Ref(instance)) = geo.get_field("Skin") else { panic!() };
        crate::sf_skin::source_bone_names(sf, geo, &sf.blocks[*instance as usize], None).unwrap()
    }
}
