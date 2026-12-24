//! VMAD (script attachment) codec for FO4 (version 5/6), FO76 (version 6, object format 2), Skyrim SE (version 5,
//! object format 1 or 2) and Starfield (version 6, object format 2). Layout per xEdit `wbVMAD*`
//! (wbDefinitionsFO4/TES5/SF1.pas).
//!
//! ```text
//! u16 version, u16 object_format, u16 script_count, Script[script_count],
//! then a fragment block chosen by the host record signature
//! (INFO/PACK, SCEN, PERK/TERM/TMLM, QUST); any other tail stays opaque.
//! ```
//! Skyrim fragment blocks carry only the fragment script's file name where
//! the other games write a full script entry (flags + properties); FO3/FNV
//! have no VMAD. Strings are u16-length-prefixed bytes kept undecoded
//! (Windows-1252 on disk, UTF-8 in Starfield).

use crate::io::{Put, Reader};
use crate::{Codec, Game};

pub type Str = Vec<u8>;

#[derive(Clone, Debug, PartialEq)]
pub struct Vmad {
    /// Layout the bytes were read with; Skyrim writes name-only fragment scripts.
    pub game: Game,
    pub version: u16,
    pub object_format: u16,
    pub scripts: Vec<Script>,
    pub tail: Tail,
}

/// Bytes after the script list.
#[derive(Clone, Debug, PartialEq)]
pub enum Tail {
    None,
    Fragments(Fragments),
    /// Host has no known fragment layout, or the fragment block did not parse.
    Opaque(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Script {
    pub name: Str,
    pub flags: u8,
    pub properties: Vec<Property>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Property {
    pub name: Str,
    /// Property status; a property the converter writes is [`PROPERTY_EDITED`].
    pub flags: u8,
    pub value: Value,
}

/// FO4 property status 1, Edited: what every vanilla property carries. 0 is invalid (xEdit
/// `wbDefinitionsFO4`).
pub const PROPERTY_EDITED: u8 = 1;

/// Script status 0, Local: a script attached on this record itself (not inherited or removed).
pub const SCRIPT_LOCAL: u8 = 0;

/// Object reference. Field order on disk depends on the object format:
/// format 2 = `u16 unused, i16 alias, u32 form_id`; otherwise
/// `u32 form_id, i16 alias, u16 unused`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Object {
    pub form_id: u32,
    pub alias: i16,
    pub unused: u16,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    None,
    Object(Object),
    String(Str),
    Int(i32),
    Float(f32),
    /// Raw byte; any non-zero is true.
    Bool(u8),
    Variable,
    Struct(Vec<Member>),
    ObjectArray(Vec<Object>),
    StringArray(Vec<Str>),
    IntArray(Vec<i32>),
    FloatArray(Vec<f32>),
    BoolArray(Vec<u8>),
    /// xEdit models type 16 as a bare u32 element count with no element bytes.
    VariableArray(u32),
    StructArray(Vec<Vec<Member>>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub name: Str,
    pub flags: u8,
    pub value: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Fragments {
    /// INFO and PACK: fragment count is popcount(flags).
    InfoPack(InfoFragments),
    Scen {
        base: InfoFragments,
        phases: Vec<PhaseFragment>,
    },
    PerkTerm(PerkFragments),
    Quest(QuestFragments),
}

#[derive(Clone, Debug, PartialEq)]
pub struct InfoFragments {
    pub version: i8,
    pub flags: u8,
    pub script: Script,
    pub fragments: Vec<SimpleFragment>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SimpleFragment {
    pub unknown: i8,
    pub script_name: Str,
    pub fragment_name: Str,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PhaseFragment {
    pub phase_flag: u8,
    pub phase_index: u8,
    pub unknown: i16,
    pub unknown1: i8,
    pub unknown2: i8,
    pub script_name: Str,
    pub fragment_name: Str,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PerkFragments {
    pub version: i8,
    pub script: Script,
    pub fragments: Vec<PerkFragment>,
    /// Bytes after the fragment rows. Empty in FO4; every FO76 PERK fragment
    /// block ends in an unexplained u16 (1 or 3), the schema's `bytes_8` field.
    pub trailing: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PerkFragment {
    pub index: u16,
    pub unused: i16,
    pub unknown: i8,
    pub script_name: Str,
    pub fragment_name: Str,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuestFragments {
    pub version: i8,
    /// When `script.name` is empty (or in Skyrim) only the name is on disk (no
    /// flags or properties), so `flags`/`properties` must stay empty for an
    /// exact encode.
    pub script: Script,
    pub fragments: Vec<QuestFragment>,
    pub aliases: Vec<QuestAlias>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuestFragment {
    pub stage: u16,
    pub unknown: i16,
    pub stage_index: i32,
    pub unknown1: i8,
    pub script_name: Str,
    pub fragment_name: Str,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuestAlias {
    /// Read with the VMAD's outer object format; `object.alias` is the alias id.
    pub object: Object,
    pub version: i16,
    pub object_format: i16,
    /// Read with this alias's own `object_format`.
    pub scripts: Vec<Script>,
}

impl Value {
    pub fn type_id(&self) -> u8 {
        match self {
            Self::None => 0,
            Self::Object(_) => 1,
            Self::String(_) => 2,
            Self::Int(_) => 3,
            Self::Float(_) => 4,
            Self::Bool(_) => 5,
            Self::Variable => 6,
            Self::Struct(_) => 7,
            Self::ObjectArray(_) => 11,
            Self::StringArray(_) => 12,
            Self::IntArray(_) => 13,
            Self::FloatArray(_) => 14,
            Self::BoolArray(_) => 15,
            Self::VariableArray(_) => 16,
            Self::StructArray(_) => 17,
        }
    }

    /// Every object reference in this value, struct members included.
    pub fn objects_mut(&mut self) -> Vec<&mut Object> {
        let mut out = Vec::new();
        self.collect_objects(&mut out);
        out
    }

    fn collect_objects<'a>(&'a mut self, out: &mut Vec<&'a mut Object>) {
        match self {
            Self::Object(object) => out.push(object),
            Self::ObjectArray(objects) => out.extend(objects.iter_mut()),
            Self::Struct(members) => members
                .iter_mut()
                .for_each(|m| m.value.collect_objects(out)),
            Self::StructArray(structs) => structs
                .iter_mut()
                .flatten()
                .for_each(|m| m.value.collect_objects(out)),
            _ => {}
        }
    }
}

impl Vmad {
    /// Every script entry: top-level, fragment-block script and quest alias scripts.
    pub fn scripts_mut(&mut self) -> Vec<&mut Script> {
        let mut out: Vec<&mut Script> = self.scripts.iter_mut().collect();
        if let Tail::Fragments(fragments) = &mut self.tail {
            match fragments {
                Fragments::InfoPack(block) | Fragments::Scen { base: block, .. } => {
                    out.push(&mut block.script)
                }
                Fragments::PerkTerm(block) => out.push(&mut block.script),
                Fragments::Quest(block) => {
                    out.push(&mut block.script);
                    for alias in &mut block.aliases {
                        out.extend(alias.scripts.iter_mut());
                    }
                }
            }
        }
        out
    }
}

pub fn has_fragment_layout(host: [u8; 4]) -> bool {
    matches!(
        &host,
        b"INFO" | b"PACK" | b"SCEN" | b"PERK" | b"TERM" | b"TMLM" | b"QUST"
    )
}

impl Codec for Vmad {
    /// Source game and the signature of the record that owns the VMAD.
    type Ctx = (Game, [u8; 4]);

    fn parse(data: &[u8], (game, host): (Game, [u8; 4])) -> Option<Self> {
        let name_only = name_only_fragment_scripts(game);
        let mut r = Reader::new(data);
        let version = r.u16()?;
        let object_format = r.u16()?;
        let script_count = r.u16()? as usize;
        let mut scripts = Vec::with_capacity(r.count(script_count, 5)?);
        for _ in 0..script_count {
            scripts.push(read_script(&mut r, object_format)?);
        }
        let tail = if r.is_empty() {
            Tail::None
        } else {
            let start = r.pos;
            match read_fragments(&mut r, host, object_format, name_only) {
                Some(fragments) if r.is_empty() => Tail::Fragments(fragments),
                _ => {
                    r.pos = start;
                    Tail::Opaque(r.rest().to_vec())
                }
            }
        };
        Some(Self {
            game,
            version,
            object_format,
            scripts,
            tail,
        })
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        self.version.put(out);
        self.object_format.put(out);
        (self.scripts.len() as u16).put(out);
        for script in &self.scripts {
            write_script(out, script, self.object_format);
        }
        match &self.tail {
            Tail::None => {}
            Tail::Opaque(bytes) => out.extend_from_slice(bytes),
            Tail::Fragments(fragments) => write_fragments(
                out,
                fragments,
                self.object_format,
                name_only_fragment_scripts(self.game),
            ),
        }
    }
}

fn name_only_fragment_scripts(game: Game) -> bool {
    game == Game::SkyrimSe
}

/// Script entry of a fragment block: just the file name in Skyrim.
fn read_block_script(r: &mut Reader, object_format: u16, name_only: bool) -> Option<Script> {
    if name_only {
        Some(Script {
            name: read_str(r)?,
            flags: 0,
            properties: Vec::new(),
        })
    } else {
        read_script(r, object_format)
    }
}

fn write_block_script(out: &mut Vec<u8>, script: &Script, object_format: u16, name_only: bool) {
    if name_only {
        write_str(out, &script.name);
    } else {
        write_script(out, script, object_format);
    }
}

fn read_str(r: &mut Reader) -> Option<Str> {
    let len = r.u16()? as usize;
    r.bytes(len).map(<[u8]>::to_vec)
}

fn write_str(out: &mut Vec<u8>, value: &[u8]) {
    (value.len() as u16).put(out);
    out.extend_from_slice(value);
}

fn read_object(r: &mut Reader, object_format: u16) -> Option<Object> {
    Some(if object_format == 2 {
        let unused = r.u16()?;
        let alias = r.i16()?;
        let form_id = r.u32()?;
        Object {
            form_id,
            alias,
            unused,
        }
    } else {
        let form_id = r.u32()?;
        let alias = r.i16()?;
        let unused = r.u16()?;
        Object {
            form_id,
            alias,
            unused,
        }
    })
}

fn write_object(out: &mut Vec<u8>, object: &Object, object_format: u16) {
    if object_format == 2 {
        object.unused.put(out);
        object.alias.put(out);
        object.form_id.put(out);
    } else {
        object.form_id.put(out);
        object.alias.put(out);
        object.unused.put(out);
    }
}

fn read_script(r: &mut Reader, object_format: u16) -> Option<Script> {
    let name = read_str(r)?;
    let flags = r.u8()?;
    let count = r.u16()? as usize;
    let properties = read_properties(r, count, object_format)?;
    Some(Script {
        name,
        flags,
        properties,
    })
}

fn read_properties(r: &mut Reader, count: usize, object_format: u16) -> Option<Vec<Property>> {
    let mut properties = Vec::with_capacity(r.count(count, 4)?);
    for _ in 0..count {
        let name = read_str(r)?;
        let ty = r.u8()?;
        let flags = r.u8()?;
        let value = read_value(r, ty, object_format)?;
        properties.push(Property { name, flags, value });
    }
    Some(properties)
}

fn write_script(out: &mut Vec<u8>, script: &Script, object_format: u16) {
    write_str(out, &script.name);
    script.flags.put(out);
    write_properties(out, &script.properties, object_format);
}

fn write_properties(out: &mut Vec<u8>, properties: &[Property], object_format: u16) {
    (properties.len() as u16).put(out);
    for property in properties {
        write_str(out, &property.name);
        property.value.type_id().put(out);
        property.flags.put(out);
        write_value(out, &property.value, object_format);
    }
}

fn read_array_len(r: &mut Reader, min_row: usize) -> Option<usize> {
    let count = usize::try_from(r.i32()?).ok()?;
    r.count(count, min_row)
}

fn read_value(r: &mut Reader, ty: u8, object_format: u16) -> Option<Value> {
    Some(match ty {
        0 => Value::None,
        1 => Value::Object(read_object(r, object_format)?),
        2 => Value::String(read_str(r)?),
        3 => Value::Int(r.i32()?),
        4 => Value::Float(r.f32()?),
        5 => Value::Bool(r.u8()?),
        6 => Value::Variable,
        7 => Value::Struct(read_struct(r, object_format)?),
        11 => {
            let n = read_array_len(r, 8)?;
            Value::ObjectArray(
                (0..n)
                    .map(|_| read_object(r, object_format))
                    .collect::<Option<_>>()?,
            )
        }
        12 => {
            let n = read_array_len(r, 2)?;
            Value::StringArray((0..n).map(|_| read_str(r)).collect::<Option<_>>()?)
        }
        13 => {
            let n = read_array_len(r, 4)?;
            Value::IntArray((0..n).map(|_| r.i32()).collect::<Option<_>>()?)
        }
        14 => {
            let n = read_array_len(r, 4)?;
            Value::FloatArray((0..n).map(|_| r.f32()).collect::<Option<_>>()?)
        }
        15 => {
            let n = read_array_len(r, 1)?;
            Value::BoolArray(r.bytes(n)?.to_vec())
        }
        16 => Value::VariableArray(r.u32()?),
        17 => {
            let n = read_array_len(r, 4)?;
            Value::StructArray(
                (0..n)
                    .map(|_| read_struct(r, object_format))
                    .collect::<Option<_>>()?,
            )
        }
        _ => return None,
    })
}

fn read_struct(r: &mut Reader, object_format: u16) -> Option<Vec<Member>> {
    let n = read_array_len(r, 4)?;
    let mut members = Vec::with_capacity(n);
    for _ in 0..n {
        let name = read_str(r)?;
        let ty = r.u8()?;
        let flags = r.u8()?;
        let value = read_value(r, ty, object_format)?;
        members.push(Member { name, flags, value });
    }
    Some(members)
}

fn write_value(out: &mut Vec<u8>, value: &Value, object_format: u16) {
    match value {
        Value::None | Value::Variable => {}
        Value::Object(object) => write_object(out, object, object_format),
        Value::String(s) => write_str(out, s),
        Value::Int(v) => v.put(out),
        Value::Float(v) => v.put(out),
        Value::Bool(v) => v.put(out),
        Value::Struct(members) => write_struct(out, members, object_format),
        Value::ObjectArray(items) => {
            (items.len() as i32).put(out);
            items
                .iter()
                .for_each(|o| write_object(out, o, object_format));
        }
        Value::StringArray(items) => {
            (items.len() as i32).put(out);
            items.iter().for_each(|s| write_str(out, s));
        }
        Value::IntArray(items) => {
            (items.len() as i32).put(out);
            items.iter().for_each(|v| v.put(out));
        }
        Value::FloatArray(items) => {
            (items.len() as i32).put(out);
            items.iter().for_each(|v| v.put(out));
        }
        Value::BoolArray(items) => {
            (items.len() as i32).put(out);
            out.extend_from_slice(items);
        }
        Value::VariableArray(count) => count.put(out),
        Value::StructArray(items) => {
            (items.len() as i32).put(out);
            items
                .iter()
                .for_each(|m| write_struct(out, m, object_format));
        }
    }
}

fn write_struct(out: &mut Vec<u8>, members: &[Member], object_format: u16) {
    (members.len() as i32).put(out);
    for member in members {
        write_str(out, &member.name);
        member.value.type_id().put(out);
        member.flags.put(out);
        write_value(out, &member.value, object_format);
    }
}

fn read_fragments(
    r: &mut Reader,
    host: [u8; 4],
    object_format: u16,
    name_only: bool,
) -> Option<Fragments> {
    Some(match &host {
        b"INFO" | b"PACK" => Fragments::InfoPack(read_info(r, object_format, name_only)?),
        b"SCEN" => {
            let base = read_info(r, object_format, name_only)?;
            let n = r.u16()? as usize;
            let mut phases = Vec::with_capacity(r.count(n, 10)?);
            for _ in 0..n {
                phases.push(PhaseFragment {
                    phase_flag: r.u8()?,
                    phase_index: r.u8()?,
                    unknown: r.i16()?,
                    unknown1: r.i8()?,
                    unknown2: r.i8()?,
                    script_name: read_str(r)?,
                    fragment_name: read_str(r)?,
                });
            }
            Fragments::Scen { base, phases }
        }
        b"PERK" | b"TERM" | b"TMLM" => {
            let version = r.i8()?;
            let script = read_block_script(r, object_format, name_only)?;
            let n = r.u16()? as usize;
            let mut fragments = Vec::with_capacity(r.count(n, 9)?);
            for _ in 0..n {
                fragments.push(PerkFragment {
                    index: r.u16()?,
                    unused: r.i16()?,
                    unknown: r.i8()?,
                    script_name: read_str(r)?,
                    fragment_name: read_str(r)?,
                });
            }
            Fragments::PerkTerm(PerkFragments {
                version,
                script,
                fragments,
                trailing: r.rest().to_vec(),
            })
        }
        b"QUST" => Fragments::Quest(read_quest(r, object_format, name_only)?),
        _ => return None,
    })
}

fn read_info(r: &mut Reader, object_format: u16, name_only: bool) -> Option<InfoFragments> {
    let version = r.i8()?;
    let flags = r.u8()?;
    let script = read_block_script(r, object_format, name_only)?;
    let fragments = (0..flags.count_ones())
        .map(|_| {
            Some(SimpleFragment {
                unknown: r.i8()?,
                script_name: read_str(r)?,
                fragment_name: read_str(r)?,
            })
        })
        .collect::<Option<_>>()?;
    Some(InfoFragments {
        version,
        flags,
        script,
        fragments,
    })
}

fn read_quest(r: &mut Reader, object_format: u16, name_only: bool) -> Option<QuestFragments> {
    let version = r.i8()?;
    let fragment_count = r.u16()? as usize;
    let name = read_str(r)?;
    let script = if name.is_empty() || name_only {
        Script {
            name,
            flags: 0,
            properties: Vec::new(),
        }
    } else {
        let flags = r.u8()?;
        let count = r.u16()? as usize;
        Script {
            name,
            flags,
            properties: read_properties(r, count, object_format)?,
        }
    };
    let mut fragments = Vec::with_capacity(r.count(fragment_count, 13)?);
    for _ in 0..fragment_count {
        fragments.push(QuestFragment {
            stage: r.u16()?,
            unknown: r.i16()?,
            stage_index: r.i32()?,
            unknown1: r.i8()?,
            script_name: read_str(r)?,
            fragment_name: read_str(r)?,
        });
    }
    let alias_count = r.u16()? as usize;
    let mut aliases = Vec::with_capacity(r.count(alias_count, 14)?);
    for _ in 0..alias_count {
        let object = read_object(r, object_format)?;
        let version = r.i16()?;
        let alias_format = r.i16()?;
        let script_count = r.u16()? as usize;
        let scripts = (0..script_count)
            .map(|_| read_script(r, alias_format as u16))
            .collect::<Option<_>>()?;
        aliases.push(QuestAlias {
            object,
            version,
            object_format: alias_format,
            scripts,
        });
    }
    Some(QuestFragments {
        version,
        script,
        fragments,
        aliases,
    })
}

fn write_info(out: &mut Vec<u8>, block: &InfoFragments, object_format: u16, name_only: bool) {
    block.version.put(out);
    block.flags.put(out);
    write_block_script(out, &block.script, object_format, name_only);
    for fragment in &block.fragments {
        fragment.unknown.put(out);
        write_str(out, &fragment.script_name);
        write_str(out, &fragment.fragment_name);
    }
}

fn write_fragments(out: &mut Vec<u8>, fragments: &Fragments, object_format: u16, name_only: bool) {
    match fragments {
        Fragments::InfoPack(block) => write_info(out, block, object_format, name_only),
        Fragments::Scen { base, phases } => {
            write_info(out, base, object_format, name_only);
            (phases.len() as u16).put(out);
            for phase in phases {
                phase.phase_flag.put(out);
                phase.phase_index.put(out);
                phase.unknown.put(out);
                phase.unknown1.put(out);
                phase.unknown2.put(out);
                write_str(out, &phase.script_name);
                write_str(out, &phase.fragment_name);
            }
        }
        Fragments::PerkTerm(block) => {
            block.version.put(out);
            write_block_script(out, &block.script, object_format, name_only);
            (block.fragments.len() as u16).put(out);
            for fragment in &block.fragments {
                fragment.index.put(out);
                fragment.unused.put(out);
                fragment.unknown.put(out);
                write_str(out, &fragment.script_name);
                write_str(out, &fragment.fragment_name);
            }
            out.extend_from_slice(&block.trailing);
        }
        Fragments::Quest(block) => {
            block.version.put(out);
            (block.fragments.len() as u16).put(out);
            write_str(out, &block.script.name);
            if !block.script.name.is_empty() && !name_only {
                block.script.flags.put(out);
                write_properties(out, &block.script.properties, object_format);
            }
            for fragment in &block.fragments {
                fragment.stage.put(out);
                fragment.unknown.put(out);
                fragment.stage_index.put(out);
                fragment.unknown1.put(out);
                write_str(out, &fragment.script_name);
                write_str(out, &fragment.fragment_name);
            }
            (block.aliases.len() as u16).put(out);
            for alias in &block.aliases {
                write_object(out, &alias.object, object_format);
                alias.version.put(out);
                alias.object_format.put(out);
                (alias.scripts.len() as u16).put(out);
                for script in &alias.scripts {
                    write_script(out, script, alias.object_format as u16);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Blob, RoundTrip, round_trip};

    fn s(out: &mut Vec<u8>, text: &str) {
        write_str(out, text.as_bytes());
    }

    /// QUST VMAD: one script with every property type, a fragment block with
    /// one stage fragment and one alias with a script.
    fn quest_fixture() -> Vec<u8> {
        let mut b = Vec::new();
        6u16.put(&mut b);
        2u16.put(&mut b);
        1u16.put(&mut b);
        s(&mut b, "MyQuestScript");
        0u8.put(&mut b);
        let props: Vec<(&str, u8, Vec<u8>)> = vec![
            ("NoneP", 0, vec![]),
            ("Obj", 1, [0u8, 0, 0xFF, 0xFF, 0x34, 0x12, 0, 0].to_vec()),
            ("Str", 2, [3u8, 0, b'a', b'b', b'c'].to_vec()),
            ("Int", 3, (-7i32).to_le_bytes().to_vec()),
            ("Flt", 4, 1.5f32.to_le_bytes().to_vec()),
            ("Bool", 5, vec![2]),
            ("Var", 6, vec![]),
            ("Strct", 7, {
                let mut m = Vec::new();
                1i32.put(&mut m);
                s(&mut m, "x");
                3u8.put(&mut m);
                1u8.put(&mut m);
                9i32.put(&mut m);
                m
            }),
            ("ObjArr", 11, {
                let mut m = Vec::new();
                1i32.put(&mut m);
                m.extend_from_slice(&[0, 0, 1, 0, 0x78, 0x56, 0x34, 0x00]);
                m
            }),
            ("StrArr", 12, [1u8, 0, 0, 0, 1, 0, b'z'].to_vec()),
            ("IntArr", 13, [1u8, 0, 0, 0, 5, 0, 0, 0].to_vec()),
            ("FltArr", 14, [1u8, 0, 0, 0, 0, 0, 0x80, 0x3F].to_vec()),
            ("BoolArr", 15, [2u8, 0, 0, 0, 1, 0].to_vec()),
            ("VarArr", 16, [0u8, 0, 0, 0].to_vec()),
            ("StrctArr", 17, [1u8, 0, 0, 0, 0, 0, 0, 0].to_vec()),
        ];
        (props.len() as u16).put(&mut b);
        for (name, ty, value) in props {
            s(&mut b, name);
            ty.put(&mut b);
            1u8.put(&mut b);
            b.extend_from_slice(&value);
        }
        3i8.put(&mut b);
        1u16.put(&mut b);
        s(&mut b, "QF_Frag");
        0u8.put(&mut b);
        0u16.put(&mut b);
        10u16.put(&mut b);
        0i16.put(&mut b);
        0i32.put(&mut b);
        1i8.put(&mut b);
        s(&mut b, "QF_Frag");
        s(&mut b, "Fragment_Stage_0010_Item_00");
        1u16.put(&mut b);
        b.extend_from_slice(&[0, 0, 4, 0, 0, 0, 0, 0]);
        6i16.put(&mut b);
        2i16.put(&mut b);
        1u16.put(&mut b);
        s(&mut b, "AliasScript");
        0u8.put(&mut b);
        0u16.put(&mut b);
        b
    }

    #[test]
    fn quest_fixture_round_trips_typed() {
        let bytes = quest_fixture();
        assert_eq!(
            round_trip::<Vmad>(&bytes, (Game::Fo4, *b"QUST")),
            RoundTrip::Exact
        );
        let vmad = Vmad::parse(&bytes, (Game::Fo4, *b"QUST")).unwrap();
        let Tail::Fragments(Fragments::Quest(quest)) = &vmad.tail else {
            panic!("expected quest fragments");
        };
        assert_eq!(quest.aliases[0].object.alias, 4);
        assert_eq!(vmad.scripts[0].properties.len(), 15);
        assert_eq!(vmad.scripts[0].properties[1].value.type_id(), 1);
    }

    #[test]
    fn object_rewrite_reaches_struct_members_and_arrays() {
        let bytes = quest_fixture();
        let mut vmad = Vmad::parse(&bytes, (Game::Fo4, *b"QUST")).unwrap();
        let mut count = 0;
        for script in vmad.scripts_mut() {
            for property in &mut script.properties {
                for object in property.value.objects_mut() {
                    object.form_id = 0;
                    count += 1;
                }
            }
        }
        assert_eq!(count, 2);
        assert_ne!(vmad.encode(), bytes);
    }

    #[test]
    fn unknown_host_tail_and_bad_type_stay_exact() {
        let mut bytes = quest_fixture();
        // A REFR has no fragment layout: the tail is opaque but still typed.
        let vmad = Vmad::parse(&bytes, (Game::Fo4, *b"REFR")).unwrap();
        assert!(matches!(vmad.tail, Tail::Opaque(_)));
        assert_eq!(vmad.encode(), bytes);
        let pos = 6 + 2 + 13 + 1 + 2 + 2 + 5;
        bytes[pos] = 99;
        assert_eq!(
            round_trip::<Vmad>(&bytes, (Game::Fo4, *b"QUST")),
            RoundTrip::ParseFailed
        );
        assert_eq!(
            Blob::<Vmad>::decode(&bytes, (Game::Fo4, *b"QUST")).encode(),
            bytes
        );
    }

    /// Shape of FO76 PERK 005727BB: no scripts, a fragment script with one
    /// object property, one fragment, then the trailing u16.
    #[test]
    fn fo76_perk_fragments_keep_trailing_u16() {
        let mut b = Vec::new();
        for v in [6u16, 2, 0] {
            v.put(&mut b);
        }
        4i8.put(&mut b);
        s(&mut b, "Fragments:Perks:PRKF_X");
        0u8.put(&mut b);
        1u16.put(&mut b);
        s(&mut b, "COMP_CaptiveFreed");
        b.extend_from_slice(&[1, 1, 0, 0, 0xFF, 0xFF, 0xB5, 0x27, 0x57, 0]);
        1u16.put(&mut b);
        b.extend_from_slice(&[0, 0, 0, 0, 1]);
        s(&mut b, "Fragments:Perks:PRKF_X");
        s(&mut b, "Fragment_Entry_00");
        3u16.put(&mut b);
        let vmad = Vmad::parse(&b, (Game::Fo76, *b"PERK")).unwrap();
        let Tail::Fragments(Fragments::PerkTerm(perk)) = &vmad.tail else {
            panic!("expected perk fragments");
        };
        assert_eq!(perk.trailing, vec![3, 0]);
        assert_eq!(vmad.encode(), b);
    }

    /// Skyrim INFO: the fragment block names its script file only.
    #[test]
    fn skyrim_info_fragment_script_is_name_only() {
        let mut b = Vec::new();
        for v in [5u16, 2, 0] {
            v.put(&mut b);
        }
        2i8.put(&mut b);
        0b11u8.put(&mut b);
        s(&mut b, "TIF__0001");
        for name in ["Fragment_0", "Fragment_1"] {
            0i8.put(&mut b);
            s(&mut b, "TIF__0001");
            s(&mut b, name);
        }
        let vmad = Vmad::parse(&b, (Game::SkyrimSe, *b"INFO")).unwrap();
        let Tail::Fragments(Fragments::InfoPack(info)) = &vmad.tail else {
            panic!("expected info fragments");
        };
        assert_eq!(info.script.name, b"TIF__0001");
        assert_eq!(info.fragments.len(), 2);
        assert_eq!(vmad.encode(), b);
        // FO4 reads a full script entry there and cannot place the rest.
        let fo4 = Vmad::parse(&b, (Game::Fo4, *b"INFO")).unwrap();
        assert!(matches!(fo4.tail, Tail::Opaque(_)));
    }

    #[test]
    fn object_format_1_layout() {
        let mut b = Vec::new();
        5u16.put(&mut b);
        1u16.put(&mut b);
        1u16.put(&mut b);
        s(&mut b, "S");
        0u8.put(&mut b);
        1u16.put(&mut b);
        s(&mut b, "P");
        1u8.put(&mut b);
        1u8.put(&mut b);
        b.extend_from_slice(&[0x78, 0x56, 0x34, 0x12, 0xFF, 0xFF, 0, 0]);
        let vmad = Vmad::parse(&b, (Game::Fo4, *b"ACTI")).unwrap();
        assert_eq!(
            vmad.scripts[0].properties[0].value,
            Value::Object(Object {
                form_id: 0x1234_5678,
                alias: -1,
                unused: 0
            })
        );
        assert_eq!(vmad.encode(), b);
    }
}
