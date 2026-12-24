//! Starfield collision type layouts and the Havok 2019 tagfiles written from them.
//! `resources/starfield_collision_types.json` holds every type (name, template parameters, parent, format, size,
//! alignment, fields, hash); each file kind lists the types it declares, writes and hashes, and [`type_section`]
//! encodes them.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use serde::Deserialize;

use super::tagged_writer::{TaggedBlobBuilder, TaggedItem};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StarfieldFile {
    Convex,
    CompressedMesh,
}

impl StarfieldFile {
    fn key(self) -> &'static str {
        match self {
            Self::Convex => "convex",
            Self::CompressedMesh => "compressedMesh",
        }
    }
}

#[derive(Deserialize)]
struct Table {
    files: HashMap<String, FileTypes>,
    types: HashMap<String, TypeDef>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FileTypes {
    pointer_slots: usize,
    types: Vec<String>,
    bodies: Vec<String>,
    hashes: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TypeDef {
    /// Set when the key is a template instance (`hkArray<..>`): the bare name the file stores.
    name: Option<String>,
    #[serde(default)]
    params: Vec<(String, Param)>,
    parent: Option<String>,
    format: Option<String>,
    subtype: Option<String>,
    version: Option<u64>,
    size: Option<u64>,
    align: Option<u64>,
    type_flags: Option<String>,
    hash: Option<String>,
    fields: Option<Vec<Field>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Param {
    Type(String),
    Value(u64),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Field {
    name: String,
    #[serde(rename = "type")]
    ty: String,
    offset: u64,
    flags: u64,
    descriptor: Option<u64>,
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        serde_json::from_str(include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/resources/starfield_collision_types.json")))
            .expect("starfield_collision_types.json parses")
    })
}

fn def(name: &str) -> &'static TypeDef {
    table().types.get(name).unwrap_or_else(|| panic!("starfield_collision_types.json has no type {name}"))
}

fn hex(value: &str) -> u64 {
    u64::from_str_radix(value.trim_start_matches("0x"), 16).unwrap_or_else(|_| panic!("bad hex {value}"))
}

fn vle(out: &mut Vec<u8>, value: u64) {
    let (width, tag) = match value {
        0..0x80 => (1, 0u64),
        ..0x4000 => (2, 0x80),
        ..0x20_0000 => (3, 0xC0),
        ..0x800_0000 => (4, 0xE0),
        ..0x8_0000_0000 => (5, 0xE8),
        _ => panic!("VLE value {value} out of range"),
    };
    let bytes = (value | tag << (8 * (width - 1))).to_be_bytes();
    out.extend_from_slice(&bytes[8 - width..]);
}

fn section(tag: &[u8; 4], leaf: bool, content: &[u8]) -> Vec<u8> {
    let head = u32::from(leaf) << 30 | (8 + content.len()) as u32;
    [&head.to_be_bytes()[..], tag, content].concat()
}

fn padded_leaf(tag: &[u8; 4], mut content: Vec<u8>, fill: u8) -> Vec<u8> {
    content.resize(content.len().next_multiple_of(4), fill);
    section(tag, true, &content)
}

fn push_unique<'a>(list: &mut Vec<&'a str>, value: &'a str) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// A type's name, then each parameter's name followed by the names its type brings in.
fn name_strings<'a>(name: &'a str, seen: &mut HashSet<&'a str>, out: &mut Vec<&'a str>) {
    if !seen.insert(name) {
        return;
    }
    let ty = def(name);
    push_unique(out, ty.name.as_deref().unwrap_or(name));
    for (param, value) in &ty.params {
        push_unique(out, param);
        if let Param::Type(param_type) = value {
            name_strings(param_type, seen, out);
        }
    }
}

/// The TYPE section (TPTR, TST1, TNA1, FST1, TBDY, THSH, TPAD) of a `file` tagfile.
pub(crate) fn type_section(file: StarfieldFile) -> &'static [u8] {
    static SECTIONS: [OnceLock<Vec<u8>>; 2] = [OnceLock::new(), OnceLock::new()];
    SECTIONS[file as usize].get_or_init(|| encode_type_section(file))
}

fn encode_type_section(file: StarfieldFile) -> Vec<u8> {
    let types = &table().files[file.key()];
    let ids: HashMap<&str, u64> = types.types.iter().enumerate().map(|(i, name)| (name.as_str(), i as u64 + 1)).collect();
    let id = |name: &str| *ids.get(name).unwrap_or_else(|| panic!("{} does not declare {name}", file.key()));
    let index = |list: &[&str], value: &str| list.iter().position(|v| *v == value).unwrap() as u64;

    let (mut strings, mut seen) = (Vec::new(), HashSet::new());
    for name in &types.types {
        name_strings(name, &mut seen, &mut strings);
    }
    let mut tna = Vec::new();
    vle(&mut tna, types.types.len() as u64 + 1);
    for name in &types.types {
        let ty = def(name);
        vle(&mut tna, index(&strings, ty.name.as_deref().unwrap_or(name)));
        vle(&mut tna, ty.params.len() as u64);
        for (param, value) in &ty.params {
            vle(&mut tna, index(&strings, param));
            vle(&mut tna, match value {
                Param::Type(param_type) => id(param_type),
                Param::Value(value) => *value,
            });
        }
    }

    let mut field_names = Vec::new();
    for name in &types.bodies {
        for field in def(name).fields.iter().flatten() {
            push_unique(&mut field_names, &field.name);
        }
    }
    let mut tbdy = Vec::new();
    for name in &types.bodies {
        let ty = def(name);
        let present = [ty.format.is_some(), ty.subtype.is_some(), ty.version.is_some(), ty.size.is_some(), ty.type_flags.is_some(), ty.fields.is_some()];
        let optional = present.iter().enumerate().fold(0, |bits, (bit, on)| bits | u64::from(*on) << bit);
        for value in [id(name), ty.parent.as_deref().map_or(0, id), optional] {
            vle(&mut tbdy, value);
        }
        let values = [
            ty.format.as_deref().map(hex),
            ty.subtype.as_deref().map(id),
            ty.version,
            ty.size,
            ty.size.and(ty.align),
            ty.type_flags.as_deref().map(hex),
        ];
        for value in values.into_iter().flatten() {
            vle(&mut tbdy, value);
        }
        if let Some(fields) = &ty.fields {
            vle(&mut tbdy, fields.len() as u64);
            for field in fields {
                vle(&mut tbdy, index(&field_names, &field.name));
                vle(&mut tbdy, field.flags);
                if let Some(descriptor) = field.descriptor {
                    vle(&mut tbdy, descriptor);
                }
                vle(&mut tbdy, field.offset);
                vle(&mut tbdy, id(&field.ty));
            }
        }
    }

    let mut thsh = Vec::new();
    vle(&mut thsh, types.hashes.len() as u64);
    for name in &types.hashes {
        vle(&mut thsh, id(name));
        let hash = def(name).hash.as_deref().unwrap_or_else(|| panic!("{name} has no hash"));
        thsh.extend_from_slice(&(hex(hash) as u32).to_le_bytes());
    }

    let terminated = |list: &[&str]| list.iter().flat_map(|s| s.bytes().chain([0])).collect::<Vec<u8>>();
    let children = [
        section(b"TPTR", true, &vec![0; 8 * types.pointer_slots]),
        padded_leaf(b"TST1", terminated(&strings), 0xFF),
        padded_leaf(b"TNA1", tna, 0),
        padded_leaf(b"FST1", terminated(&field_names), 0xFF),
        padded_leaf(b"TBDY", tbdy, 0),
        padded_leaf(b"THSH", thsh, 0),
        section(b"TPAD", true, &[]),
    ]
    .concat();
    section(b"TYPE", false, &children)
}

/// Byte size of one `name` element: its own, else its parent's, else the end of its last field.
fn type_size(name: &str) -> usize {
    let ty = def(name);
    if let Some(size) = ty.size {
        return size as usize;
    }
    if let Some(parent) = &ty.parent {
        let size = type_size(parent);
        if size > 0 {
            return size;
        }
    }
    ty.fields.iter().flatten().map(|f| f.offset as usize + type_size(&f.ty)).max().unwrap_or(0)
}

/// Offset and type of the dotted field `path` inside `name`, searching parents at each step.
fn field(name: &str, path: &str) -> (usize, &'static str) {
    let (mut at, mut ty) = (0, table().types.get_key_value(name).map(|(k, _)| k.as_str()).unwrap_or_else(|| panic!("no type {name}")));
    for part in path.split('.') {
        let mut owner = ty;
        let found = loop {
            let owner_def = def(owner);
            if let Some(f) = owner_def.fields.iter().flatten().find(|f| f.name == part) {
                break f;
            }
            owner = owner_def.parent.as_deref().unwrap_or_else(|| panic!("{name} has no field {path}"));
        };
        at += found.offset as usize;
        ty = &found.ty;
    }
    (at, ty)
}

/// `value` as the upper 16 bits of its f32, rounded: the `hkHalf16` encoding.
pub(crate) fn half16(value: f32) -> [u8; 2] {
    (((value.to_bits() + 0x8000) >> 16) as u16).to_le_bytes()
}

pub(crate) struct Object {
    type_name: &'static str,
    head: u8,
    count: usize,
    data: Vec<u8>,
    /// Pointer sites: (byte offset, the pointer field's type).
    pointers: Vec<(usize, &'static str)>,
}

impl Object {
    pub(crate) fn new(type_name: &'static str) -> Self {
        Self::with_head(type_name, 0x10, 1)
    }

    pub(crate) fn array(type_name: &'static str, count: usize) -> Self {
        Self::with_head(type_name, 0x20, count)
    }

    fn with_head(type_name: &'static str, head: u8, count: usize) -> Self {
        Self { type_name, head, count, data: vec![0; type_size(type_name) * count], pointers: Vec::new() }
    }

    pub(crate) fn bytes(mut self, data: Vec<u8>) -> Self {
        assert_eq!(data.len(), self.data.len(), "{} x{} bytes", self.type_name, self.count);
        self.data = data;
        self
    }

    pub(crate) fn set(mut self, path: &str, bytes: &[u8]) -> Self {
        let (at, _) = field(self.type_name, path);
        self.data[at..at + bytes.len()].copy_from_slice(bytes);
        self
    }

    pub(crate) fn f32s(self, path: &str, values: &[f32]) -> Self {
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.set(path, &bytes)
    }

    pub(crate) fn ptr(mut self, path: &str, item: usize) -> Self {
        let (at, ty) = field(self.type_name, path);
        self.data[at..at + 4].copy_from_slice(&(item as u32).to_le_bytes());
        self.pointers.push((at, ty));
        self
    }
}

/// A `file` tagfile whose items 1.. are `objects`, laid out in DATA in the order `layout`, each 16-byte aligned.
pub(crate) fn write_file(file: StarfieldFile, objects: &[Object], layout: &[usize]) -> Vec<u8> {
    assert_eq!(layout.len(), objects.len(), "layout names every item once");
    let types = &table().files[file.key()];
    let id = |name: &str| types.types.iter().position(|n| n == name).unwrap_or_else(|| panic!("{} does not declare {name}", file.key())) as u32 + 1;
    let mut data = Vec::new();
    let mut items = vec![TaggedItem { kind: 0, type_idx: 0, data_offset: 0, count: 0 }; objects.len() + 1];
    let mut groups: Vec<(u32, Vec<u32>)> = Vec::new();
    for &item in layout {
        let object = &objects[item - 1];
        data.resize(data.len().next_multiple_of(16), 0);
        let at = data.len();
        for (site, ty) in &object.pointers {
            let (ty, site) = (id(ty), (at + site) as u32);
            match groups.iter_mut().find(|(group, _)| *group == ty) {
                Some((_, sites)) => sites.push(site),
                None => groups.push((ty, vec![site])),
            }
        }
        items[item] = TaggedItem { kind: u32::from(object.head), type_idx: id(object.type_name), data_offset: at as u32, count: object.count as u32 };
        data.extend_from_slice(&object.data);
    }
    data.resize(data.len().next_multiple_of(16), 0);
    groups.sort_unstable_by_key(|(ty, _)| *ty);
    let mut ptch = Vec::new();
    for (ty, mut sites) in groups {
        sites.sort_unstable();
        for value in [ty, sites.len() as u32].into_iter().chain(sites) {
            ptch.extend_from_slice(&value.to_le_bytes());
        }
    }
    let mut builder = TaggedBlobBuilder::new("20190200");
    builder.set_type_section(type_section(file).to_vec());
    builder.set_data(data);
    builder.set_items(items);
    builder.set_ptch_trailer(ptch);
    builder.build()
}

pub(crate) fn material(friction: f32, restitution: f32) -> Object {
    Object::array("hknpMaterial", 1)
        .set("dynamicFriction", &half16(friction))
        .set("staticFriction", &half16(friction))
        .set("restitution", &half16(restitution))
        .set("frictionCombinePolicy", &[1])
        .set("restitutionCombinePolicy", &[2])
        .f32s("weldingTolerance", &[0.05])
        // The engine's largest real (0x7F7FFFEE), a little under f32::MAX.
        .f32s("maxContactImpulse", &[3.402_82e38])
        .f32s("fractionOfClippedImpulseToApply", &[1.0])
        .set("massChangerHeavyObjectFactor", &half16(1.0))
        .set("disablingCollisionsBetweenCvxCvxDynamicObjectsDistance", &half16(5.0))
}

pub(crate) fn body((flags, filter, motion_type): (u32, u32, u8)) -> Object {
    Object::array("hknpPhysicsSystemData::bodyCinfoWithAttachment", 1)
        .set("flags", &flags.to_le_bytes())
        .set("collisionFilterInfo", &filter.to_le_bytes())
        .set("motionType", &[motion_type])
        // Invalid ids leave the quality, motion properties, body and motion to the engine.
        .set("qualityId", &[0xFF])
        .set("motionPropertiesId", &u16::MAX.to_le_bytes())
        .set("desiredBodyId.serialAndIndex", &0x00FF_FFFFu32.to_le_bytes())
        .set("motionId", &0x7FFF_FFFFu32.to_le_bytes())
        .set("attachedBody", &(-1i32).to_le_bytes())
        .f32s("orientation", &[0.0, 0.0, 0.0, 1.0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hkx::tag0_rewrite::Tag0;

    #[test]
    fn written_type_sections_read_back_as_the_table() {
        for file in [StarfieldFile::Convex, StarfieldFile::CompressedMesh] {
            let blob = write_file(file, &[], &[]);
            let registry = Tag0::parse(&blob).unwrap().registry;
            let types = &table().files[file.key()];
            assert_eq!(registry.types.len(), types.types.len() + 1);
            for name in &types.bodies {
                let ty = def(name);
                let read = &registry.types[types.types.iter().position(|n| n == name).unwrap() + 1];
                assert_eq!(read.name, ty.name.as_deref().unwrap_or(name));
                assert_eq!(read.parent_id, ty.parent.as_deref().map_or(0, |p| types.types.iter().position(|n| n == p).unwrap() + 1), "{name}");
                let fields: Vec<_> = read.fields.iter().map(|f| (f.name.as_str(), f.offset, registry.types[f.type_id].name.as_str())).collect();
                let expected: Vec<_> = ty.fields.iter().flatten().map(|f| (f.name.as_str(), f.offset as usize, def(&f.ty).name.as_deref().unwrap_or(&f.ty))).collect();
                assert_eq!(fields, expected, "{name}");
                assert!(ty.fields.iter().flatten().all(|f| (f.flags & 0x80 != 0) == f.descriptor.is_some()), "{name}");
            }
            assert!(types.hashes.iter().all(|name| def(name).hash.is_some()));
        }
    }

    #[test]
    fn written_pointers_address_items_of_their_target_type() {
        let convex = crate::collision::payload::build_convex_collision(&crate::test_support::icosahedron()).unwrap();
        let triangle = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let mesh = crate::collision::starfield_compressed_mesh::build_starfield_compressed_mesh(&triangle, &[[0, 1, 2]], (0, 1, 0)).unwrap();
        for (file, blob, expected_sites) in [(StarfieldFile::Convex, convex, 14), (StarfieldFile::CompressedMesh, mesh, 12)] {
            let names = &table().files[file.key()].types;
            let tag = Tag0::parse(&blob).unwrap();
            let mut sites = 0;
            for group in &tag.patches {
                let Param::Type(target) = &def(&names[group.type_id as usize - 1]).params[0].1 else { panic!("pointer type without a target") };
                for (item, at) in &group.sites {
                    let index = u32::from_le_bytes(tag.items[*item].data[*at..*at + 4].try_into().unwrap()) as usize;
                    let mut ty = names[tag.items[index].type_id - 1].as_str();
                    while ty != target {
                        ty = def(ty).parent.as_deref().unwrap_or_else(|| panic!("{} item {index} is no {target}", file.key()));
                    }
                    sites += 1;
                }
            }
            assert_eq!(sites, expected_sites, "{}", file.key());
        }
    }
}
