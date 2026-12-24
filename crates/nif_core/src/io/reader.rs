use std::io::{Cursor, Read, Seek, SeekFrom};

use indexmap::IndexMap;

use crate::expr::{EvalContext, NifExpr, Value};
use crate::model::{NifBlock, NifFile, NifHeader, NifValue, RawBlockContext};
use crate::schema::{FieldDef, NifSchema};

use super::basic_io::{BasicReader, IoError};

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("io: {0}")]
    Io(#[from] IoError),
    #[error("read: {0}")]
    Other(String),
}

pub fn pack_version(v: (u8, u8, u8, u8)) -> u32 {
    ((v.0 as u32) << 24) | ((v.1 as u32) << 16) | ((v.2 as u32) << 8) | (v.3 as u32)
}

pub fn parse_version_string(s: &str) -> (u8, u8, u8, u8) {
    let mut parts = [0u8; 4];
    for (i, p) in s.split('.').take(4).enumerate() {
        parts[i] = p.trim().parse::<u32>().unwrap_or(0).min(255) as u8;
    }
    (parts[0], parts[1], parts[2], parts[3])
}

pub fn parse_header_version_string(header: &str) -> (u8, u8, u8, u8) {
    let bytes = header.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut dots = 0;
            let mut j = i;
            while j < bytes.len() {
                let b = bytes[j];
                if b.is_ascii_digit() {
                    j += 1;
                } else if b == b'.' {
                    dots += 1;
                    j += 1;
                } else {
                    break;
                }
            }
            if dots == 3 {
                let slice = &header[start..j];
                let parts: Vec<&str> = slice.split('.').collect();
                if parts.len() == 4 {
                    let a = parts[0].parse::<u32>().unwrap_or(0).min(255) as u8;
                    let b = parts[1].parse::<u32>().unwrap_or(0).min(255) as u8;
                    let c = parts[2].parse::<u32>().unwrap_or(0).min(255) as u8;
                    let d = parts[3].parse::<u32>().unwrap_or(0).min(255) as u8;
                    return (a, b, c, d);
                }
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    (0, 0, 0, 0)
}

fn nif_to_eval(v: &NifValue) -> Value {
    match v {
        NifValue::Null => Value::Null,
        NifValue::Bool(b) => Value::Bool(*b),
        NifValue::Int(i) => Value::Int(*i),
        NifValue::UInt(u) => Value::Int(*u as i64),
        NifValue::Float(f) => Value::Float(*f),
        NifValue::FloatNan(_) => Value::Int(0),
        NifValue::Ref(r) => Value::Int(*r as i64),
        NifValue::String(s) => Value::Bool(!s.trim_matches('\0').trim().is_empty()),
        _ => Value::Int(0),
    }
}

struct BlockCtx<'a> {
    block_fields: &'a IndexMap<String, NifValue>,
    version_packed: u32,
    user_version: u32,
    bs_version: u32,
    arg: Value,
}

impl<'a> EvalContext for BlockCtx<'a> {
    fn get_field(&self, path: &str) -> Value {
        // Block-local fields win, so a struct-scoped ARG beats a global.
        if let Some(v) = self.block_fields.get(path) {
            return nif_to_eval(v);
        }
        match path {
            "Version" => Value::Int(self.version_packed as i64),
            "User Version" | "User Version 2" => Value::Int(self.user_version as i64),
            "BS Header\\BS Version" => Value::Int(self.bs_version as i64),
            "ARG" => self.arg.clone(),
            "INFINITY" => Value::Float(f64::INFINITY),
            _ => Value::Null,
        }
    }
    fn get_field_len(&self, path: &str) -> Option<usize> {
        match self.block_fields.get(path) {
            Some(NifValue::Array(v)) => Some(v.len()),
            Some(NifValue::Bytes(b)) => Some(b.len()),
            _ => None,
        }
    }
    fn get_field_len2(&self, path: &str) -> Option<usize> {
        match self.block_fields.get(path) {
            Some(NifValue::Array(v)) => Some(
                v.iter()
                    .map(|item| match item {
                        NifValue::Array(row) => row.len(),
                        _ => 1,
                    })
                    .sum(),
            ),
            Some(NifValue::Bytes(b)) => Some(b.len()),
            _ => None,
        }
    }
}

pub fn read_header<R: Read + Seek>(reader: &mut BasicReader<R>) -> Result<NifHeader, ReadError> {
    let mut h = NifHeader::default();
    h.header_string = reader.read_header_string()?;
    h.version = parse_header_version_string(&h.header_string);
    h.version_packed = pack_version(h.version);
    let ver = h.version_packed;

    // Copyright strings (version <= 3.1.0.0)
    if ver <= 0x03010000 {
        for _ in 0..3 {
            reader.read_header_string()?;
        }
    }

    // FileVersion (ulittle32), since 3.1.0.1
    if ver >= 0x03010001 {
        reader.read_ulittle32()?;
    }

    // Endian Type byte, since 20.0.0.3. Older files are little-endian; record that, since the default 0 (big) would be
    // written after a later version change.
    if ver >= 0x14000003 {
        h.endian_type = reader.read_byte()?;
        reader.big_endian = h.endian_type == 0;
    } else {
        h.endian_type = 1;
    }

    // User Version (uint), since 10.0.1.8
    if ver >= 0x0A000108 {
        h.user_version = reader.read_uint()?;
    }

    // Num Blocks (uint), since 3.1.0.1
    if ver >= 0x03010001 {
        h.num_blocks = reader.read_uint()?;
    }

    let ver_10012: u32 = 0x0A000102;
    let ver_20207: u32 = 0x14020007;
    let ver_20005: u32 = 0x14000005;
    let ver_10100: u32 = 0x0A010000;
    let ver_20004: u32 = 0x14000004;
    let has_bs_header = ver == ver_10012
        || ((ver == ver_20207
            || ver == ver_20005
            || (ver >= ver_10100 && ver <= ver_20004 && h.user_version <= 11))
            && h.user_version >= 3);

    if has_bs_header {
        h.bs_version = reader.read_ulittle32()?;
        h.creator = reader.read_export_string()?;
        if h.bs_version > 130 {
            reader.read_uint()?; // unknown int
        }
        h.export_info = Vec::new();
        if h.bs_version < 131 {
            h.export_info.push(reader.read_export_string()?); // process script
        }
        h.export_info.push(reader.read_export_string()?); // export script
        if h.bs_version >= 103 && h.bs_version < 170 {
            h.export_info.push(reader.read_export_string()?); // max filepath
        }
        if h.bs_version >= 170 {
            let sf_len = reader.read_byte()? as usize;
            if sf_len > 0 {
                h.sf_export_data = reader.read_n_bytes(sf_len)?;
            }
        }
    }

    // Metadata (ByteArray), since 30.0.0.0
    if ver >= 0x1E000000 {
        let meta_size = reader.read_uint()? as usize;
        if meta_size > 0 {
            let _ = reader.read_n_bytes(meta_size)?;
        }
    }

    // Block types, since 5.0.0.1
    if ver >= 0x05000001 {
        let num_types = reader.read_ushort()? as usize;
        h.block_type_names = Vec::with_capacity(reader.capacity_for(num_types));
        for _ in 0..num_types {
            h.block_type_names.push(reader.read_sized_string()?);
        }
        h.block_type_index = Vec::with_capacity(reader.capacity_for(h.num_blocks as usize));
        for _ in 0..h.num_blocks as usize {
            let raw = reader.read_ushort()?;
            h.block_type_index.push(raw & 0x7FFF);
        }
    }

    // Block sizes, since 20.2.0.5
    if ver >= 0x14020005 {
        h.block_sizes = Vec::with_capacity(reader.capacity_for(h.num_blocks as usize));
        for _ in 0..h.num_blocks as usize {
            h.block_sizes.push(reader.read_uint()?);
        }
    }

    // String table, since 20.1.0.1
    if ver >= 0x14010001 {
        let num_strings = reader.read_uint()? as usize;
        h.max_string_length = reader.read_uint()?;
        h.strings = Vec::with_capacity(reader.capacity_for(num_strings));
        for _ in 0..num_strings {
            h.strings.push(reader.read_sized_string()?);
        }
    }

    // Groups, since 5.0.0.6
    if ver >= 0x05000006 {
        h.num_groups = reader.read_uint()?;
        h.groups = Vec::with_capacity(reader.capacity_for(h.num_groups as usize));
        for _ in 0..h.num_groups as usize {
            h.groups.push(reader.read_uint()?);
        }
    }

    Ok(h)
}

fn should_read_field(
    fdef: &FieldDef,
    block_fields: &IndexMap<String, NifValue>,
    actual_type: &str,
    schema: &NifSchema,
    version_packed: u32,
    user_version: u32,
    bs_version: u32,
) -> bool {
    if fdef.is_abstract {
        return false;
    }
    if let Some(since) = fdef.since {
        let sp = pack_version(parse_version_string(since));
        if version_packed < sp {
            return false;
        }
    }
    if let Some(until) = fdef.until {
        let up = pack_version(parse_version_string(until));
        if version_packed > up {
            return false;
        }
    }
    if let Some(vc) = fdef.vercond {
        if !vc.is_empty() {
            let ctx = BlockCtx {
                block_fields,
                version_packed,
                user_version,
                bs_version,
                arg: Value::Null,
            };
            match NifExpr::cached(vc) {
                Ok(e) => {
                    if !e.evaluate_bool(&ctx) {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
    }
    if let Some(c) = fdef.cond {
        if !c.is_empty() {
            let ctx = BlockCtx {
                block_fields,
                version_packed,
                user_version,
                bs_version,
                arg: Value::Null,
            };
            match NifExpr::cached(c) {
                Ok(e) => {
                    if !e.evaluate_bool(&ctx) {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
    }
    if let Some(only_t) = fdef.only_t {
        if !schema.is_subtype_of(actual_type, only_t) {
            return false;
        }
    }
    if let Some(exclude_t) = fdef.exclude_t {
        if schema.is_subtype_of(actual_type, exclude_t) {
            return false;
        }
    }
    true
}

fn resolve_length(
    length_expr: &str,
    block_fields: &IndexMap<String, NifValue>,
    version_packed: u32,
    user_version: u32,
    bs_version: u32,
) -> usize {
    if let Some(v) = block_fields.get(length_expr) {
        return v.as_usize();
    }
    let ctx = BlockCtx {
        block_fields,
        version_packed,
        user_version,
        bs_version,
        arg: Value::Null,
    };
    match NifExpr::cached(length_expr) {
        Ok(e) => {
            let v = e.evaluate(&ctx).as_int();
            if v < 0 { 0 } else { v as usize }
        }
        Err(_) => 0,
    }
}

fn resolve_arg(
    arg_str: &str,
    block_fields: &IndexMap<String, NifValue>,
    version_packed: u32,
    user_version: u32,
    bs_version: u32,
) -> Value {
    let ctx = BlockCtx {
        block_fields,
        version_packed,
        user_version,
        bs_version,
        arg: Value::Null,
    };
    match NifExpr::cached(arg_str) {
        Ok(e) => e.evaluate(&ctx),
        Err(_) => Value::Null,
    }
}

fn eval_to_nif(v: &Value) -> NifValue {
    match v {
        Value::Int(i) => NifValue::Int(*i),
        Value::Float(f) => NifValue::Float(*f),
        Value::Bool(b) => NifValue::Bool(*b),
        Value::Null => NifValue::Null,
    }
}

fn read_fast_array<R: Read + Seek>(
    type_name: &str,
    count: usize,
    reader: &mut BasicReader<R>,
) -> Option<Result<Vec<NifValue>, IoError>> {
    if count == 0 {
        return Some(Ok(Vec::new()));
    }
    Some(match type_name {
        "int" => reader.read_bulk_i32(count),
        "Ref" | "Ptr" => reader.read_bulk_i32(count).map(|v| {
            v.into_iter()
                .map(|x| match x {
                    NifValue::Int(i) => NifValue::Ref(i as i32),
                    other => other,
                })
                .collect()
        }),
        "uint" | "StringOffset" | "ulittle32" => reader.read_bulk_u32(count),
        "float" => reader.read_bulk_f32(count),
        "ushort" => reader.read_bulk_u16(count),
        "short" | "BlockTypeIndex" => reader.read_bulk_i16(count),
        "byte" => reader.read_bulk_u8(count),
        "sbyte" => reader.read_bulk_i8(count),
        _ => return None,
    })
}

fn read_triangle_array<R: Read + Seek>(
    count: usize,
    reader: &mut BasicReader<R>,
) -> Result<Vec<NifValue>, IoError> {
    let raw = reader.read_n_bytes(count * 6)?;
    let be = reader.big_endian;
    Ok(raw
        .chunks_exact(6)
        .map(|chunk| {
            let mut fields = IndexMap::new();
            for (name, bytes) in [
                ("v1", [chunk[0], chunk[1]]),
                ("v2", [chunk[2], chunk[3]]),
                ("v3", [chunk[4], chunk[5]]),
            ] {
                let value = if be {
                    u16::from_be_bytes(bytes)
                } else {
                    u16::from_le_bytes(bytes)
                };
                fields.insert(name.to_string(), NifValue::UInt(value as u64));
            }
            NifValue::Struct(fields)
        })
        .collect())
}

fn read_float_vec3<R: Read + Seek>(reader: &mut BasicReader<R>) -> Result<NifValue, IoError> {
    let mut fields = IndexMap::new();
    fields.insert("x".to_string(), reader.read_float()?);
    fields.insert("y".to_string(), reader.read_float()?);
    fields.insert("z".to_string(), reader.read_float()?);
    Ok(NifValue::Struct(fields))
}

fn read_half_vec3<R: Read + Seek>(reader: &mut BasicReader<R>) -> Result<NifValue, IoError> {
    let mut fields = IndexMap::new();
    fields.insert("x".to_string(), reader.read_hfloat()?);
    fields.insert("y".to_string(), reader.read_hfloat()?);
    fields.insert("z".to_string(), reader.read_hfloat()?);
    Ok(NifValue::Struct(fields))
}

fn read_normbyte_vec3<R: Read + Seek>(reader: &mut BasicReader<R>) -> Result<NifValue, IoError> {
    let mut fields = IndexMap::new();
    fields.insert("x".to_string(), NifValue::Float(reader.read_normbyte()?));
    fields.insert("y".to_string(), NifValue::Float(reader.read_normbyte()?));
    fields.insert("z".to_string(), NifValue::Float(reader.read_normbyte()?));
    Ok(NifValue::Struct(fields))
}

fn read_half_tex_coord<R: Read + Seek>(reader: &mut BasicReader<R>) -> Result<NifValue, IoError> {
    let mut fields = IndexMap::with_capacity(2);
    fields.insert("u".to_string(), reader.read_hfloat()?);
    fields.insert("v".to_string(), reader.read_hfloat()?);
    Ok(NifValue::Struct(fields))
}

fn read_byte_color4<R: Read + Seek>(reader: &mut BasicReader<R>) -> Result<NifValue, IoError> {
    let mut fields = IndexMap::with_capacity(4);
    fields.insert("r".to_string(), NifValue::UInt(reader.read_byte()? as u64));
    fields.insert("g".to_string(), NifValue::UInt(reader.read_byte()? as u64));
    fields.insert("b".to_string(), NifValue::UInt(reader.read_byte()? as u64));
    fields.insert("a".to_string(), NifValue::UInt(reader.read_byte()? as u64));
    Ok(NifValue::Struct(fields))
}

fn read_fixed_array<R: Read + Seek>(
    count: usize,
    reader: &mut BasicReader<R>,
    mut read_item: impl FnMut(&mut BasicReader<R>) -> Result<NifValue, IoError>,
) -> Result<NifValue, IoError> {
    let mut items = Vec::with_capacity(reader.capacity_for(count));
    for _ in 0..count {
        items.push(read_item(reader)?);
    }
    Ok(NifValue::Array(items))
}

fn read_bs_vertex_data<R: Read + Seek>(
    type_name: &str,
    attributes: u64,
    reader: &mut BasicReader<R>,
) -> Result<NifValue, IoError> {
    let mut field_count = 0;
    field_count += 2 * usize::from(attributes & 0x1 != 0);
    field_count += usize::from(attributes & 0x2 != 0);
    field_count += 2 * usize::from(attributes & 0x8 != 0);
    field_count += 2 * usize::from(attributes & 0x18 == 0x18);
    field_count += usize::from(attributes & 0x20 != 0);
    field_count += usize::from(attributes & 0x4 != 0);
    field_count += 2 * usize::from(attributes & 0x40 != 0);
    field_count += usize::from(attributes & 0x100 != 0);
    let mut fields = IndexMap::with_capacity(field_count);
    if type_name == "BSVertexDataSSE" {
        if attributes & 0x1 != 0 {
            fields.insert("Vertex".to_string(), read_float_vec3(reader)?);
        }
        if attributes & 0x11 == 0x11 {
            fields.insert("Bitangent X".to_string(), reader.read_float()?);
        }
        if attributes & 0x11 == 0x1 {
            fields.insert(
                "Unused W".to_string(),
                NifValue::UInt(reader.read_uint()? as u64),
            );
        }
    } else if attributes & 0x401 == 0x401 {
        fields.insert("Vertex".to_string(), read_float_vec3(reader)?);
        if attributes & 0x411 == 0x411 {
            fields.insert("Bitangent X".to_string(), reader.read_float()?);
        }
        if attributes & 0x411 == 0x401 {
            fields.insert(
                "Unused W".to_string(),
                NifValue::UInt(reader.read_uint()? as u64),
            );
        }
    } else if attributes & 0x401 == 0x1 {
        fields.insert("Vertex".to_string(), read_half_vec3(reader)?);
        if attributes & 0x411 == 0x11 {
            fields.insert("Bitangent X".to_string(), reader.read_hfloat()?);
        }
        if attributes & 0x411 == 0x1 {
            fields.insert(
                "Unused W".to_string(),
                NifValue::UInt(reader.read_ushort()? as u64),
            );
        }
    }

    if attributes & 0x2 != 0 {
        fields.insert("UV".to_string(), read_half_tex_coord(reader)?);
    }
    if attributes & 0x8 != 0 {
        fields.insert("Normal".to_string(), read_normbyte_vec3(reader)?);
        fields.insert(
            "Bitangent Y".to_string(),
            NifValue::Float(reader.read_normbyte()?),
        );
    }
    if attributes & 0x18 == 0x18 {
        fields.insert("Tangent".to_string(), read_normbyte_vec3(reader)?);
        fields.insert(
            "Bitangent Z".to_string(),
            NifValue::Float(reader.read_normbyte()?),
        );
    }
    if attributes & 0x20 != 0 {
        fields.insert("Vertex Colors".to_string(), read_byte_color4(reader)?);
    }
    if attributes & 0x4 != 0 {
        fields.insert("UV 2".to_string(), read_half_tex_coord(reader)?);
    }
    if attributes & 0x40 != 0 {
        fields.insert(
            "Bone Weights".to_string(),
            read_fixed_array(4, reader, |r| r.read_hfloat())?,
        );
        fields.insert(
            "Bone Indices".to_string(),
            read_fixed_array(4, reader, |r| Ok(NifValue::UInt(r.read_byte()? as u64)))?,
        );
    }
    if attributes & 0x100 != 0 {
        fields.insert("Eye Data".to_string(), reader.read_float()?);
    }

    debug_assert_eq!(fields.len(), field_count);
    Ok(NifValue::Struct(fields))
}

pub(crate) fn bs_vertex_data_size(type_name: &str, attributes: u64) -> usize {
    let position = if type_name == "BSVertexDataSSE" {
        if attributes & 0x1 != 0 { 16 } else { 0 }
    } else if attributes & 0x401 == 0x401 {
        16
    } else if attributes & 0x401 == 0x1 {
        8
    } else {
        0
    };
    position
        + 4 * usize::from(attributes & 0x2 != 0)
        + 4 * usize::from(attributes & 0x8 != 0)
        + 4 * usize::from(attributes & 0x18 == 0x18)
        + 4 * usize::from(attributes & 0x20 != 0)
        + 4 * usize::from(attributes & 0x4 != 0)
        + 12 * usize::from(attributes & 0x40 != 0)
        + 4 * usize::from(attributes & 0x100 != 0)
}

fn read_bs_vertex_data_array<R: Read + Seek>(
    type_name: &str,
    count: usize,
    attributes: u64,
    reader: &mut BasicReader<R>,
) -> Result<Vec<NifValue>, IoError> {
    let mut out = Vec::with_capacity(reader.capacity_for(count));
    for _ in 0..count {
        out.push(read_bs_vertex_data(type_name, attributes, reader)?);
    }
    Ok(out)
}

pub(crate) fn decode_raw_vertex_data(raw: &[u8], layout: crate::model::RawVertexLayout) -> Vec<NifValue> {
    let count = raw.len().checked_div(layout.stride()).unwrap_or(0);
    let mut reader = BasicReader::new(Cursor::new(raw));
    read_bs_vertex_data_array(layout.element_type(), count, layout.attributes, &mut reader)
        .expect("the vertex count was taken from the byte length")
}

pub(crate) fn decode_raw_triangles(raw: &[u8]) -> Vec<NifValue> {
    read_triangle_array(raw.len() / 6, &mut BasicReader::new(Cursor::new(raw)))
        .expect("the triangle count was taken from the byte length")
}

/// Fields of a little-endian NiTransformData block left whole ([`NifReadOptions::serialized_bulk_data`]), read into
/// `block`. The layout is game-independent, so any 20.2.0.7 header decodes it.
pub(crate) fn decode_transform_data(block: &mut NifBlock, raw: &[u8]) -> Result<(), ReadError> {
    read_block_fields(
        block,
        &mut BasicReader::new(Cursor::new(raw)),
        Some(raw.len() as u32),
        &crate::schema::SCHEMA,
        0x14020007,
        12,
        130,
        &[],
        NifReadOptions::compact_lean(),
    )
    .map(drop)
}

fn read_value<R: Read + Seek>(
    type_name: &str,
    template: Option<&str>,
    arg: Option<&Value>,
    parent_fields: &IndexMap<String, NifValue>,
    schema: &NifSchema,
    reader: &mut BasicReader<R>,
    version_packed: u32,
    user_version: u32,
    bs_version: u32,
    strings: &[String],
    depth: u32,
    options: NifReadOptions,
) -> Result<NifValue, ReadError> {
    let mut tn: &str = type_name;
    if tn == "#T#" {
        if let Some(t) = template {
            tn = t;
        }
    }

    if schema.get_basic(tn).is_some()
        || matches!(
            tn,
            "string" | "bool" | "NiFixedString" | "SizedString" | "SizedString16"
        )
    {
        return Ok(reader.read_basic(tn, version_packed, strings)?);
    }
    if let Some(e) = schema.get_enum(tn) {
        return Ok(reader.read_basic(e.storage, version_packed, strings)?);
    }
    if let Some(b) = schema.get_bitflag(tn) {
        return Ok(reader.read_basic(b.storage, version_packed, strings)?);
    }
    if let Some(b) = schema.get_bitfield(tn) {
        return Ok(reader.read_basic(b.storage, version_packed, strings)?);
    }
    if schema.get_struct(tn).is_some() {
        return read_struct(
            tn,
            template,
            arg,
            parent_fields,
            schema,
            reader,
            version_packed,
            user_version,
            bs_version,
            strings,
            depth + 1,
            options,
        );
    }
    Ok(NifValue::UInt(reader.read_uint()? as u64))
}

fn read_struct<R: Read + Seek>(
    type_name: &str,
    template: Option<&str>,
    arg: Option<&Value>,
    _parent_fields: &IndexMap<String, NifValue>,
    schema: &NifSchema,
    reader: &mut BasicReader<R>,
    version_packed: u32,
    user_version: u32,
    bs_version: u32,
    strings: &[String],
    depth: u32,
    options: NifReadOptions,
) -> Result<NifValue, ReadError> {
    let s = match schema.get_struct(type_name) {
        Some(s) => s,
        None => return Err(ReadError::Other(format!("unknown struct: {}", type_name))),
    };

    let mut fields: IndexMap<String, NifValue> = IndexMap::new();
    if let Some(arg_val) = arg {
        if !matches!(arg_val, Value::Null) {
            fields.insert("ARG".to_string(), eval_to_nif(arg_val));
        }
    }

    for fdef in s.fields.iter() {
        if !should_read_field(
            fdef,
            &fields,
            type_name,
            schema,
            version_packed,
            user_version,
            bs_version,
        ) {
            continue;
        }

        let key = if let Some(sfx) = fdef.suffix {
            format!("{}:{}", fdef.name, sfx)
        } else {
            fdef.name.to_string()
        };

        let val = read_field_value(
            fdef,
            &mut fields,
            type_name,
            template,
            schema,
            reader,
            version_packed,
            user_version,
            bs_version,
            strings,
            depth,
            options,
        )?;
        fields.insert(key, val);
    }

    fields.shift_remove("ARG");
    Ok(NifValue::Struct(fields))
}

fn read_field_value<R: Read + Seek>(
    fdef: &FieldDef,
    block_fields: &mut IndexMap<String, NifValue>,
    actual_type: &str,
    struct_template: Option<&str>,
    schema: &NifSchema,
    reader: &mut BasicReader<R>,
    version_packed: u32,
    user_version: u32,
    bs_version: u32,
    strings: &[String],
    depth: u32,
    options: NifReadOptions,
) -> Result<NifValue, ReadError> {
    let mut field_type: &str = fdef.type_name;
    let mut field_template: Option<&str> = fdef.template;
    if let Some(tmpl) = struct_template {
        if field_type == "#T#" {
            field_type = tmpl;
        }
        if field_template == Some("#T#") {
            field_template = Some(tmpl);
        }
    }

    if fdef.is_binary {
        if let Some(len_expr) = fdef.length {
            let count = resolve_length(
                len_expr,
                block_fields,
                version_packed,
                user_version,
                bs_version,
            );
            let bytes = reader.read_n_bytes(count)?;
            return Ok(NifValue::Bytes(bytes));
        }
        return Ok(NifValue::Bytes(Vec::new()));
    }

    if fdef.recursive && depth > 64 {
        return Ok(NifValue::Null);
    }

    let arg_val = fdef
        .arg
        .map(|a| resolve_arg(a, block_fields, version_packed, user_version, bs_version));

    if let Some(len_expr) = fdef.length {
        let count = resolve_length(
            len_expr,
            block_fields,
            version_packed,
            user_version,
            bs_version,
        );

        if let Some(width_expr) = fdef.width {
            let widths: Option<Vec<usize>> = block_fields.get(width_expr).and_then(|v| match v {
                NifValue::Array(arr) => Some(arr.iter().map(|x| x.as_usize()).collect()),
                _ => None,
            });
            let uniform_width: usize = if widths.is_none() {
                resolve_length(
                    width_expr,
                    block_fields,
                    version_packed,
                    user_version,
                    bs_version,
                )
            } else {
                0
            };

            let mut outer = Vec::with_capacity(reader.capacity_for(count));
            for i in 0..count {
                let w = match &widths {
                    Some(v) => v.get(i).copied().unwrap_or(0),
                    None => uniform_width,
                };
                let mut row = Vec::with_capacity(reader.capacity_for(w));
                for _ in 0..w {
                    let v = read_value(
                        field_type,
                        field_template,
                        arg_val.as_ref(),
                        block_fields,
                        schema,
                        reader,
                        version_packed,
                        user_version,
                        bs_version,
                        strings,
                        depth,
                        options,
                    )?;
                    row.push(v);
                }
                outer.push(NifValue::Array(row));
            }
            return Ok(NifValue::Array(outer));
        }

        if options.compact_byte_array_data
            && actual_type == "ByteArray"
            && fdef.name == "Data"
            && field_type == "byte"
            && field_template.is_none()
        {
            return Ok(NifValue::Bytes(reader.read_n_bytes(count)?));
        }

        if options.serialized_shape_geometry
            && depth == 0
            && field_template.is_none()
            && !reader.big_endian
            && schema.is_subtype_of(actual_type, "BSTriShape")
        {
            let element_size = match (fdef.name, field_type) {
                ("Triangles", "Triangle") => 6,
                ("Vertex Data", "BSVertexData" | "BSVertexDataSSE") => {
                    let attributes = arg_val.as_ref().map(Value::as_int).unwrap_or(0).max(0) as u64;
                    bs_vertex_data_size(field_type, attributes)
                }
                _ => 0,
            };
            // Vertices with no attributes have no bytes and decode to empty structs.
            if element_size > 0 {
                return Ok(NifValue::Bytes(reader.read_n_bytes(count * element_size)?));
            }
        }

        if options.raw_geometry_arrays && field_template.is_none() && !reader.big_endian {
            let element_size = match field_type {
                "Triangle" => Some(6),
                "BSVertexData" | "BSVertexDataSSE" => {
                    let attributes = arg_val.as_ref().map(Value::as_int).unwrap_or(0).max(0) as u64;
                    Some(bs_vertex_data_size(field_type, attributes))
                }
                _ => None,
            };
            if let Some(element_size) = element_size {
                return Ok(NifValue::Bytes(reader.read_n_bytes(count * element_size)?));
            }
        }

        if field_type == "Triangle" && field_template.is_none() {
            return Ok(NifValue::Array(read_triangle_array(count, reader)?));
        }

        if matches!(field_type, "BSVertexData" | "BSVertexDataSSE") && field_template.is_none() {
            let attributes = arg_val.as_ref().map(Value::as_int).unwrap_or(0).max(0) as u64;
            return Ok(NifValue::Array(read_bs_vertex_data_array(
                field_type, count, attributes, reader,
            )?));
        }

        if let Some(res) = read_fast_array(field_type, count, reader) {
            return Ok(NifValue::Array(res?));
        }

        let mut out = Vec::with_capacity(reader.capacity_for(count));
        for _ in 0..count {
            let v = read_value(
                field_type,
                field_template,
                arg_val.as_ref(),
                block_fields,
                schema,
                reader,
                version_packed,
                user_version,
                bs_version,
                strings,
                depth,
                options,
            )?;
            out.push(v);
        }
        return Ok(NifValue::Array(out));
    }

    if fdef.recursive {
        return read_struct(
            field_type,
            field_template,
            arg_val.as_ref(),
            block_fields,
            schema,
            reader,
            version_packed,
            user_version,
            bs_version,
            strings,
            depth + 1,
            options,
        );
    }

    read_value(
        field_type,
        field_template,
        arg_val.as_ref(),
        block_fields,
        schema,
        reader,
        version_packed,
        user_version,
        bs_version,
        strings,
        depth,
        options,
    )
}

pub struct NifReader;

#[derive(Clone, Copy)]
pub(crate) struct NifReadOptions {
    retain_original_metadata: bool,
    compact_byte_array_data: bool,
    raw_geometry_arrays: bool,
    serialized_shape_geometry: bool,
    serialized_transform_data: bool,
}

impl NifReadOptions {
    const fn full() -> Self {
        Self {
            retain_original_metadata: true,
            compact_byte_array_data: false,
            raw_geometry_arrays: false,
            serialized_shape_geometry: false,
            serialized_transform_data: false,
        }
    }

    const fn lean() -> Self {
        Self { retain_original_metadata: false, ..Self::full() }
    }

    pub(crate) const fn compact_lean() -> Self {
        Self { compact_byte_array_data: true, ..Self::lean() }
    }

    pub(crate) const fn raw_arrays_lean() -> Self {
        Self { raw_geometry_arrays: true, ..Self::compact_lean() }
    }

    /// Like [`Self::compact_lean`], and also leaves two kinds of data as raw bytes (a value tree would be 50-90 times larger):
    /// each BSTriShape's "Vertex Data" and "Triangles", with the layout recorded on the block
    /// ([`crate::model::NifBlock::raw_vertex_layout`]), and each NiTransformData block, whole, as its `remainder` with no
    /// fields (one layout in every 20.2.0.7 game, so it writes back as read). Decode it with
    /// [`crate::model::NifBlock::inflate_transform_data`] before reading its fields.
    pub(crate) const fn serialized_bulk_data() -> Self {
        Self { serialized_shape_geometry: true, serialized_transform_data: true, ..Self::compact_lean() }
    }
}

fn read_block_fields<R: Read + Seek>(
    block: &mut NifBlock,
    reader: &mut BasicReader<R>,
    expected_size: Option<u32>,
    schema: &NifSchema,
    version_packed: u32,
    user_version: u32,
    bs_version: u32,
    strings: &[String],
    options: NifReadOptions,
) -> Result<bool, ReadError> {
    let block_start = reader.pos();
    let mut complete = true;
    let all_fields = schema.get_all_field_plan(&block.type_name);
    if !all_fields.is_empty() {
        for entry in all_fields.iter() {
            let fdef = entry.fdef;
            if !should_read_field(
                fdef,
                &block.fields,
                &block.type_name,
                schema,
                version_packed,
                user_version,
                bs_version,
            ) {
                continue;
            }
            let result = read_field_value(
                fdef,
                &mut block.fields,
                &block.type_name,
                None,
                schema,
                reader,
                version_packed,
                user_version,
                bs_version,
                strings,
                0,
                options,
            );
            match result {
                Ok(val) => {
                    if options.serialized_shape_geometry && matches!(val, NifValue::Bytes(_)) {
                        match (fdef.name, fdef.type_name) {
                            ("Vertex Data", "BSVertexData" | "BSVertexDataSSE") => {
                                let attributes = fdef
                                    .arg
                                    .map(|arg| resolve_arg(arg, &block.fields, version_packed, user_version, bs_version))
                                    .map_or(0, |arg| arg.as_int().max(0) as u64);
                                block.raw_vertex_layout = Some(crate::model::RawVertexLayout {
                                    sse: fdef.type_name == "BSVertexDataSSE",
                                    attributes,
                                });
                            }
                            ("Triangles", "Triangle") => {
                                block.raw_vertex_layout.get_or_insert_default();
                            }
                            _ => {}
                        }
                    }
                    block.fields.insert(entry.key.clone(), val);
                }
                Err(_) => {
                    complete = false;
                    break;
                }
            }
        }
        block.fields.shift_remove("ARG");
    } else if let Some(size) = expected_size {
        block.remainder = reader.read_n_bytes(size as usize)?;
    }

    if let Some(size) = expected_size {
        let bytes_read = (reader.pos() - block_start) as u32;
        if bytes_read < size {
            let rem = (size - bytes_read) as usize;
            let r = reader.read_n_bytes(rem)?;
            if block.remainder.is_empty() {
                block.remainder = r;
            } else {
                block.remainder.extend(r);
            }
        }
    }

    Ok(complete)
}

/// Whether the header's block sizes end inside the file but not at its footer. Some FNV meshes carry such a stale table, and
/// the blocks' own fields say where each one ends. A table that runs past the end is a truncated file, which the sized reads reject.
fn block_sizes_are_stale<R: Read + Seek>(reader: &mut BasicReader<R>, header: &NifHeader) -> Result<bool, IoError> {
    let start = reader.pos();
    let len = start + reader.remaining();
    let table_end = start + header.block_sizes.iter().map(|&size| u64::from(size)).sum::<u64>();
    if table_end + 4 > len {
        return Ok(false);
    }
    reader.seek(table_end)?;
    let num_roots = reader.read_uint()?;
    reader.seek(start)?;
    Ok(table_end + 4 + 4 * u64::from(num_roots) != len)
}

impl NifReader {
    /// Reads only the blocks that can hold external asset dependencies. Sized-block NIFs skip geometry payloads without
    /// building their values; older formats have no block boundaries and need the full reader.
    pub fn read_referenced_asset_paths<R: Read + Seek>(
        source: R,
        schema: &NifSchema,
    ) -> Result<Option<crate::model::ReferencedAssetPaths>, ReadError> {
        let mut reader = BasicReader::new(source);
        let header = read_header(&mut reader)?;
        if header.version_packed < 0x14020005
            || header.block_sizes.len() != header.num_blocks as usize
            || block_sizes_are_stale(&mut reader, &header)?
        {
            return Ok(None);
        }

        let blocks_start = reader.pos();
        let file_len = reader
            .reader
            .seek(SeekFrom::End(0))
            .map_err(IoError::from)?;
        reader.seek(blocks_start)?;

        let mut nif = NifFile {
            header,
            ..Default::default()
        };
        let v = nif.header.version_packed;
        let uv = nif.header.user_version;
        let bv = nif.header.bs_version;

        for block_idx in 0..nif.header.num_blocks as usize {
            let type_idx = nif
                .header
                .block_type_index
                .get(block_idx)
                .copied()
                .unwrap_or(0) as usize;
            let type_name = nif
                .header
                .block_type_names
                .get(type_idx)
                .cloned()
                .unwrap_or_else(|| "NiUnknown".to_string());
            let size = nif.header.block_sizes[block_idx] as u64;
            let block_start = reader.pos();
            let block_end = block_start.checked_add(size).ok_or_else(|| {
                ReadError::Other(format!("block {block_idx} extends past u64 range"))
            })?;
            if block_end > file_len {
                return Err(ReadError::Other(format!(
                    "block {block_idx} extends past end of file"
                )));
            }

            let is_dependency_block = matches!(
                type_name.as_str(),
                "BSShaderTextureSet"
                    | "TallGrassShaderProperty"
                    | "BSShaderNoLightingProperty"
                    | "BSSkyShaderProperty"
                    | "BSLightingShaderProperty"
                    | "BSEffectShaderProperty"
            );
            if !is_dependency_block {
                reader.seek(block_end)?;
                continue;
            }

            let block_bytes = reader.read_n_bytes(size as usize)?;
            let mut block_reader = BasicReader::new(Cursor::new(block_bytes.as_slice()));
            block_reader.big_endian = reader.big_endian;
            let mut block = NifBlock::new(block_idx, &type_name);
            read_block_fields(
                &mut block,
                &mut block_reader,
                Some(size as u32),
                schema,
                v,
                uv,
                bv,
                &nif.header.strings,
                NifReadOptions::full(),
            )?;
            nif.blocks.push(block);
        }

        Ok(Some(nif.referenced_asset_paths()))
    }

    pub fn read(data: &[u8], schema: &NifSchema) -> Result<NifFile, ReadError> {
        Self::read_with_options(data, schema, NifReadOptions::full())
    }

    /// Decodes a NIF without keeping per-block source bytes or the content hashes only raw-block reuse uses when writing.
    pub fn read_lean(data: &[u8], schema: &NifSchema) -> Result<NifFile, ReadError> {
        Self::read_with_options(data, schema, NifReadOptions::lean())
    }

    pub(crate) fn read_with_options(
        data: &[u8],
        schema: &NifSchema,
        options: NifReadOptions,
    ) -> Result<NifFile, ReadError> {
        let cursor = Cursor::new(data);
        let mut reader = BasicReader::new(cursor);
        let mut nif = NifFile::default();
        nif.header = read_header(&mut reader)?;

        let v = nif.header.version_packed;
        let uv = nif.header.user_version;
        let bv = nif.header.bs_version;

        if nif.header.num_blocks == 0 {
            return Ok(nif);
        }
        let sizes_stale = !nif.header.block_sizes.is_empty() && block_sizes_are_stale(&mut reader, &nif.header)?;

        for block_idx in 0..nif.header.num_blocks as usize {
            let type_idx = nif
                .header
                .block_type_index
                .get(block_idx)
                .copied()
                .unwrap_or(0) as usize;
            // Before 5.0.0.1 there is no block type table: each block opens with its type name.
            let type_name = if v < 0x05000001 {
                reader.read_sized_string()?
            } else {
                nif.header
                    .block_type_names
                    .get(type_idx)
                    .cloned()
                    .unwrap_or_else(|| "NiUnknown".to_string())
            };

            if (0x05000001..=0x0A01006A).contains(&v) && !type_name.starts_with("bhk") {
                let tag = reader.read_uint()?;
                if tag != 0 {
                    return Err(ReadError::Other(format!("non-zero legacy block tag {tag:#x} at block {block_idx}")));
                }
            }
            let block_start = reader.pos();
            let expected_size = nif.header.block_sizes.get(block_idx).copied();

            let mut block = NifBlock::new(block_idx, &type_name);

            if let Some(size) = expected_size {
                let mut complete = true;
                if options.retain_original_metadata {
                    let block_bytes = reader.read_n_bytes(size as usize)?;
                    let mut block_reader = BasicReader::new(Cursor::new(block_bytes.as_slice()));
                    block_reader.big_endian = reader.big_endian;
                    complete = read_block_fields(
                        &mut block,
                        &mut block_reader,
                        Some(size),
                        schema,
                        v,
                        uv,
                        bv,
                        &nif.header.strings,
                        options,
                    )?;
                    block.original_bytes = Some(block_bytes);
                    block.original_content_hash = Some(block.content_hash());
                } else {
                    let block_end = block_start.checked_add(size as u64).ok_or_else(|| {
                        ReadError::Other(format!("block {block_idx} extends past u64 range"))
                    })?;
                    if block_end > data.len() as u64 {
                        return Err(IoError::Io(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "failed to fill whole buffer",
                        ))
                        .into());
                    }
                    let block_bytes = &data[block_start as usize..block_end as usize];
                    if options.serialized_transform_data && type_name == "NiTransformData" && !reader.big_endian {
                        // Whole, like a block of unknown type: the writer emits a remainder as it is.
                        block.remainder = block_bytes.to_vec();
                    } else {
                        let mut block_reader = BasicReader::new(Cursor::new(block_bytes));
                        block_reader.big_endian = reader.big_endian;
                        complete = read_block_fields(
                            &mut block,
                            &mut block_reader,
                            Some(size),
                            schema,
                            v,
                            uv,
                            bv,
                            &nif.header.strings,
                            options,
                        )?;
                    }
                    reader.seek(block_end)?;
                }
                if !complete && sizes_stale {
                    let mut whole = BasicReader::new(Cursor::new(data));
                    whole.big_endian = reader.big_endian;
                    whole.seek(block_start)?;
                    let mut parsed = NifBlock::new(block_idx, &type_name);
                    if read_block_fields(&mut parsed, &mut whole, None, schema, v, uv, bv, &nif.header.strings, options)? {
                        let block_end = whole.pos();
                        if options.retain_original_metadata {
                            parsed.original_bytes = Some(data[block_start as usize..block_end as usize].to_vec());
                            parsed.original_content_hash = Some(parsed.content_hash());
                        }
                        block = parsed;
                        reader.seek(block_end)?;
                    }
                }
            } else {
                read_block_fields(
                    &mut block,
                    &mut reader,
                    None,
                    schema,
                    v,
                    uv,
                    bv,
                    &nif.header.strings,
                    options,
                )?;
                let block_end = reader.pos();
                if options.retain_original_metadata
                    && block_start <= block_end
                    && block_end <= data.len() as u64
                {
                    let start = block_start as usize;
                    let end = block_end as usize;
                    block.original_bytes = Some(data[start..end].to_vec());
                    block.original_content_hash = Some(block.content_hash());
                }
            }

            nif.blocks.push(block);
        }

        // Footer, since 3.3.0.13
        if v >= 0x0303000D {
            let num_roots = reader.read_uint().unwrap_or(0) as usize;
            let mut roots = Vec::with_capacity(reader.capacity_for(num_roots));
            for _ in 0..num_roots {
                match reader.read_int() {
                    Ok(r) => roots.push(r),
                    Err(_) => break,
                }
            }
            nif.header.footer_roots = roots;
        }

        nif.raw_block_context = Some(RawBlockContext::from_header(&nif.header));
        Ok(nif)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::NifSchema;
    use std::io::Cursor;

    #[test]
    fn early_oblivion_block_tags_exclude_havok_and_roundtrip() {
        let mut bytes = b"Gamebryo File Format, Version 10.1.0.106\n".to_vec();
        for value in [0x0A01006Au32, 10, 3, 5] { bytes.extend(value.to_le_bytes()); }
        bytes.extend([1, 0, 1, 0, 1, 0]);
        bytes.extend(2u16.to_le_bytes());
        for name in ["NiStringExtraData", "bhkCollisionObject"] {
            bytes.extend((name.len() as u32).to_le_bytes());
            bytes.extend(name.as_bytes());
        }
        for index in [0u16, 1, 0] { bytes.extend(index.to_le_bytes()); }
        bytes.extend(0u32.to_le_bytes());
        let first_tag = bytes.len();
        bytes.extend(0u32.to_le_bytes());
        for text in ["First", "Value"] {
            bytes.extend((text.len() as u32).to_le_bytes());
            bytes.extend(text.as_bytes());
        }
        bytes.extend((-1i32).to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend((-1i32).to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        for text in ["Last", "Other"] {
            bytes.extend((text.len() as u32).to_le_bytes());
            bytes.extend(text.as_bytes());
        }
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(0i32.to_le_bytes());
        let schema = NifSchema::from_generated();
        let mut nif = NifReader::read(&bytes, &schema).unwrap();
        assert_eq!(nif.blocks[0].get_field("Name"), Some(&NifValue::String("First".into())));
        assert_eq!(nif.blocks[1].get_field("Body"), Some(&NifValue::Ref(-1)));
        assert_eq!(nif.blocks[2].get_field("String Data"), Some(&NifValue::String("Other".into())));
        assert_eq!(nif.header.footer_roots, [0]);
        assert_eq!(crate::io::NifWriter::write(&mut nif, &schema).unwrap(), bytes);
        bytes[first_tag] = 1;
        assert!(NifReader::read(&bytes, &schema).unwrap_err().to_string().contains("non-zero legacy block tag"));
    }

    #[test]
    fn netimmerse_4_blocks_open_with_their_type_name() {
        let mut bytes = b"NetImmerse File Format, Version 4.0.0.2\n".to_vec();
        for value in [0x04000002u32, 2] { bytes.extend(value.to_le_bytes()); }
        let name = |bytes: &mut Vec<u8>, text: &str| {
            bytes.extend((text.len() as u32).to_le_bytes());
            bytes.extend(text.as_bytes());
        };
        // Name, Extra Data (until 4.2.2.0), Controller, Flags, Threshold: marker_divine's alpha.
        for flags in [237u16, 4109] {
            name(&mut bytes, "NiAlphaProperty");
            name(&mut bytes, "");
            bytes.extend([(-1i32).to_le_bytes(), (-1i32).to_le_bytes()].concat());
            bytes.extend(flags.to_le_bytes());
            bytes.push(0);
        }
        bytes.extend([1u32.to_le_bytes(), 1u32.to_le_bytes()].concat());
        let nif = NifReader::read(&bytes, &NifSchema::from_generated()).unwrap();
        assert_eq!(nif.blocks.iter().map(|block| block.type_name.as_str()).collect::<Vec<_>>(), ["NiAlphaProperty"; 2]);
        assert_eq!(nif.blocks[1].get_field("Flags").map(NifValue::as_i64), Some(4109));
        assert_eq!(nif.header.footer_roots, [1]);
    }

    #[test]
    fn dependency_reader_matches_full_reader_across_asset_path_blocks() {
        let mut nif = NifFile::new("fo4");

        let mut lighting = IndexMap::new();
        lighting.insert(
            "Name".to_string(),
            NifValue::String("Materials\\Landscape\\Rock.bgsm".to_string()),
        );
        nif.add_block("BSLightingShaderProperty", Some(lighting));

        let mut texture_set = IndexMap::new();
        texture_set.insert(
            "Textures".to_string(),
            NifValue::Array(vec![
                NifValue::String("Textures\\Landscape\\Rock_d.dds".to_string()),
                NifValue::String("textures/landscape/rock_d.dds".to_string()),
                NifValue::String("Textures\\Landscape\\Rock_n.dds".to_string()),
            ]),
        );
        nif.add_block("BSShaderTextureSet", Some(texture_set));

        let mut tall_grass = IndexMap::new();
        tall_grass.insert(
            "File Name".to_string(),
            NifValue::String("Textures\\Grass\\Tall.dds".to_string()),
        );
        nif.add_block("TallGrassShaderProperty", Some(tall_grass));

        let mut no_lighting = IndexMap::new();
        no_lighting.insert(
            "File Name".to_string(),
            NifValue::String("Textures\\Effects\\NoLight.dds".to_string()),
        );
        nif.add_block("BSShaderNoLightingProperty", Some(no_lighting));

        let mut effect = IndexMap::new();
        effect.insert(
            "Source Texture".to_string(),
            NifValue::String("Textures\\Effects\\Source.dds".to_string()),
        );
        effect.insert(
            "Greyscale Texture".to_string(),
            NifValue::String("Textures\\Effects\\Grey.dds".to_string()),
        );
        effect.insert(
            "Env Map Texture".to_string(),
            NifValue::String("Textures\\Effects\\Env.dds".to_string()),
        );
        effect.insert(
            "Normal Texture".to_string(),
            NifValue::String("Textures\\Effects\\Normal.dds".to_string()),
        );
        effect.insert(
            "Env Mask Texture".to_string(),
            NifValue::String("Textures\\Effects\\Mask.dds".to_string()),
        );
        nif.add_block("BSEffectShaderProperty", Some(effect));

        let mut unrelated = IndexMap::new();
        unrelated.insert(
            "Name".to_string(),
            NifValue::String("unrelated".to_string()),
        );
        nif.add_block("NiNode", Some(unrelated));

        let bytes = nif.to_bytes().expect("serialize fixture");
        let schema = NifSchema::from_generated();
        let full = NifReader::read(&bytes, &schema)
            .expect("full parse")
            .referenced_asset_paths();
        let selective = NifReader::read_referenced_asset_paths(Cursor::new(bytes), &schema)
            .expect("selective parse")
            .expect("sized FO76 fixture");

        assert_eq!(selective, full);
        assert_eq!(selective.materials, vec!["materials/landscape/rock.bgsm"],);
        assert_eq!(
            selective.textures,
            vec![
                "textures/landscape/rock_d.dds",
                "textures/landscape/rock_n.dds",
                "textures/grass/tall.dds",
                "textures/effects/nolight.dds",
                "textures/effects/source.dds",
                "textures/effects/grey.dds",
                "textures/effects/env.dds",
                "textures/effects/normal.dds",
                "textures/effects/mask.dds",
            ]
        );
    }

    #[test]
    fn dependency_reader_rejects_sized_block_past_end_of_file() {
        let mut nif = NifFile::new("fo76");
        nif.add_block("NiNode", None);
        let bytes = nif.to_bytes().expect("serialize fixture");
        let mut header_reader = BasicReader::new(Cursor::new(bytes.as_slice()));
        let header = read_header(&mut header_reader).expect("read fixture header");
        let block_end = header_reader.pos() as usize + header.block_sizes[0] as usize;
        let truncated = bytes[..block_end - 1].to_vec();

        let schema = NifSchema::from_generated();
        assert!(NifReader::read(&truncated, &schema).is_err());
        assert!(NifReader::read_referenced_asset_paths(Cursor::new(truncated), &schema).is_err());
    }

    #[test]
    fn lean_reader_matches_lossless_decode_without_original_metadata() {
        let mut nif = NifFile::new("fo4");
        nif.blocks[0].set_field(
            "Scale",
            NifValue::FloatNan(crate::model::FLOAT_NAN_TAG | 0x7FC0_0001),
        );
        let bytes = nif.to_bytes().expect("serialize fixture");
        let schema = NifSchema::from_generated();
        let lossless = NifReader::read(&bytes, &schema).expect("lossless parse");
        let lean = NifReader::read_lean(&bytes, &schema).expect("lean parse");

        assert_eq!(format!("{:?}", lean.header), format!("{:?}", lossless.header));
        assert_eq!(lean.blocks.len(), lossless.blocks.len());
        for (lean_block, lossless_block) in lean.blocks.iter().zip(&lossless.blocks) {
            assert_eq!(lean_block.block_id, lossless_block.block_id);
            assert_eq!(lean_block.type_name, lossless_block.type_name);
            assert_eq!(lean_block.fields, lossless_block.fields);
            assert_eq!(lean_block.remainder, lossless_block.remainder);
            assert!(lean_block.original_bytes.is_none());
            assert!(lean_block.original_content_hash.is_none());
            assert!(lossless_block.original_bytes.is_some());
            assert!(lossless_block.original_content_hash.is_some());
        }
        assert_eq!(lean.raw_block_context, lossless.raw_block_context);
        assert_eq!(lean.referenced_asset_paths(), lossless.referenced_asset_paths());
    }

    #[test]
    fn compact_byte_array_option_preserves_public_loaders_and_binary_output() {
        let payload = vec![0, 1, 127, 128, 254, 255];
        let mut source = NifFile::new("fo76");
        source.add_block(
            "bhkPhysicsSystem",
            Some(IndexMap::from([(
                "Binary Data".to_string(),
                crate::cloth::bytes_to_byte_array(&payload),
            )])),
        );
        let bytes = source.to_bytes().expect("serialize ByteArray fixture");
        let schema = NifSchema::from_generated();

        let mut full = NifReader::read(&bytes, &schema).expect("full parse");
        let legacy = full.blocks[1].get_field("Binary Data").expect("Binary Data");
        assert!(matches!(
            legacy,
            NifValue::Struct(fields) if matches!(fields.get("Data"), Some(NifValue::Array(_)))
        ));

        let lean = NifReader::read_lean(&bytes, &schema).expect("lean parse");
        let legacy = lean.blocks[1].get_field("Binary Data").expect("Binary Data");
        assert!(matches!(
            legacy,
            NifValue::Struct(fields) if matches!(fields.get("Data"), Some(NifValue::Array(_)))
        ));

        let mut compact = NifReader::read_with_options(
            &bytes,
            &schema,
            NifReadOptions::compact_lean(),
        )
        .expect("compact parse");
        let compact_data = compact.blocks[1].get_field("Binary Data").expect("Binary Data");
        assert!(matches!(
            compact_data,
            NifValue::Struct(fields) if matches!(fields.get("Data"), Some(NifValue::Bytes(data)) if data == &payload)
        ));

        assert_eq!(full.to_bytes().unwrap(), compact.to_bytes().unwrap());
    }

    #[test]
    fn bs_vertex_data_size_matches_decoded_vertex() {
        for type_name in ["BSVertexData", "BSVertexDataSSE"] {
            for attributes in 0..0x800u64 {
                let mut reader = BasicReader::new(Cursor::new(vec![0u8; 64]));
                read_bs_vertex_data(type_name, attributes, &mut reader).unwrap();
                assert_eq!(
                    reader.pos() as usize,
                    bs_vertex_data_size(type_name, attributes),
                    "{type_name} {attributes:#x}"
                );
            }
        }
    }

    fn raw_arrays_fixture() -> Vec<u8> {
        let vertex = |x: f32, u: f64| {
            NifValue::Struct(IndexMap::from([
                ("Vertex".to_string(), NifValue::Vec3([x, 2.0, 3.0])),
                ("Unused W".to_string(), NifValue::UInt(0)),
                (
                    "UV".to_string(),
                    NifValue::Struct(IndexMap::from([
                        ("u".to_string(), NifValue::Float(u)),
                        ("v".to_string(), NifValue::Float(0.5)),
                    ])),
                ),
                ("Normal".to_string(), NifValue::Vec3([0.0, 0.0, 1.0])),
                ("Bitangent Y".to_string(), NifValue::Float(0.0)),
            ]))
        };
        let triangle = |v: [u64; 3]| {
            NifValue::Struct(IndexMap::from([
                ("v1".to_string(), NifValue::UInt(v[0])),
                ("v2".to_string(), NifValue::UInt(v[1])),
                ("v3".to_string(), NifValue::UInt(v[2])),
            ]))
        };
        let mut nif = NifFile::new("fo4");
        let shape = nif.add_block(
            "BSTriShape",
            Some(IndexMap::from([
                ("Name".to_string(), NifValue::String("Shape".to_string())),
                ("Vertex Desc".to_string(), NifValue::UInt(0xB000_0003_0204)),
                ("Num Triangles".to_string(), NifValue::UInt(2)),
                ("Num Vertices".to_string(), NifValue::UInt(3)),
                (
                    "Vertex Data".to_string(),
                    NifValue::Array(vec![vertex(1.0, 0.0), vertex(-4.0, 1.0), vertex(7.5, 0.25)]),
                ),
                (
                    "Triangles".to_string(),
                    NifValue::Array(vec![triangle([0, 1, 2]), triangle([2, 1, 0])]),
                ),
            ])),
        );
        nif.blocks[0].set_field("Num Children", NifValue::UInt(1));
        nif.blocks[0].set_field("Children", NifValue::Array(vec![NifValue::Ref(shape as i32)]));
        nif.add_block(
            "bhkPhysicsSystem",
            Some(IndexMap::from([(
                "Binary Data".to_string(),
                crate::cloth::bytes_to_byte_array(&[9, 8, 7, 6, 5]),
            )])),
        );
        nif.to_bytes().expect("serialize raw-array fixture")
    }

    #[test]
    fn raw_arrays_reader_keeps_bulk_payload_bytes_and_decodes_the_rest() {
        let bytes = raw_arrays_fixture();
        let schema = NifSchema::from_generated();
        let full = NifReader::read(&bytes, &schema).expect("full parse");
        let raw = NifFile::from_bytes_raw_arrays(&bytes, None).expect("raw-array parse");

        assert_eq!(raw.blocks.len(), full.blocks.len());
        for (raw_block, full_block) in raw.blocks.iter().zip(&full.blocks) {
            assert!(raw_block.original_bytes.is_none());
            assert_eq!(raw_block.fields.len(), full_block.fields.len());
            for (name, value) in &full_block.fields {
                if !matches!(name.as_str(), "Vertex Data" | "Triangles" | "Binary Data") {
                    assert_eq!(raw_block.fields.get(name), Some(value), "{name}");
                }
            }
        }

        let shape = &raw.blocks[1];
        let Some(NifValue::Bytes(vertices)) = shape.get_field("Vertex Data") else {
            panic!("raw vertex data");
        };
        let Some(NifValue::Bytes(triangles)) = shape.get_field("Triangles") else {
            panic!("raw triangles");
        };
        assert_eq!(vertices.len(), 3 * 16);
        assert_eq!(triangles, &[0, 0, 1, 0, 2, 0, 2, 0, 1, 0, 0, 0]);
        let original = full.blocks[1].original_bytes.as_ref().unwrap();
        assert!(original.ends_with(&[vertices.as_slice(), triangles].concat()));

        let Some(NifValue::Struct(binary)) = raw.blocks[2].get_field("Binary Data") else {
            panic!("raw Binary Data");
        };
        assert_eq!(binary.get("Data"), Some(&NifValue::Bytes(vec![9, 8, 7, 6, 5])));
    }

    #[test]
    fn serialized_shape_geometry_decodes_and_writes_like_decoded_geometry() {
        let bytes = raw_arrays_fixture();
        let schema = NifSchema::from_generated();
        let decoded = || NifReader::read_with_options(&bytes, &schema, NifReadOptions::compact_lean()).unwrap();
        let serialized =
            || NifReader::read_with_options(&bytes, &schema, NifReadOptions::serialized_bulk_data()).unwrap();

        let shape = &serialized().blocks[1];
        assert_eq!(shape.raw_vertex_data().map(|(raw, layout)| (raw.len(), layout.attributes, layout.stride())), Some((48, 0xB, 16)));
        assert_eq!(shape.raw_triangles().map(<[u8]>::len), Some(12));
        assert_eq!(shape.vertex_data().as_ref(), decoded().blocks[1].vertex_data().as_ref());

        let mut inflated = serialized();
        inflated.inflate_geometry();
        for (inflated, decoded) in inflated.blocks.iter().zip(&decoded().blocks) {
            assert_eq!(inflated.fields, decoded.fields);
            assert!(inflated.raw_vertex_layout.is_none());
        }
        let mut restored = serialized();
        let taken = restored.blocks[1].inflate_geometry().expect("serialized geometry");
        restored.blocks[1].restore_raw_geometry(taken);
        assert_eq!(restored.blocks[1].fields, serialized().blocks[1].fields);

        type Edit = (&'static str, u64);
        let cases: [&[Edit]; 6] = [
            &[],
            &[("Vertex Desc", 0x3000_0003_0203)],
            &[("Num Vertices", 5)],
            &[("Num Vertices", 2)],
            &[("Num Triangles", 4)],
            &[("Num Triangles", 1), ("Num Vertices", 1)],
        ];
        for edits in cases {
            let write = |mut nif: NifFile| {
                for (field, value) in edits {
                    nif.blocks[1].set_field(field, NifValue::UInt(*value));
                }
                nif.to_bytes().unwrap()
            };
            assert!(write(serialized()) == write(decoded()), "{edits:?}");
        }
        assert!(serialized().to_bytes().unwrap() == bytes);
    }

    #[test]
    fn lean_reader_matches_lossless_errors_and_unknown_block_remainder() {
        let mut nif = NifFile::new("fo4");
        let mut bytes = nif.to_bytes().expect("serialize fixture");
        let type_name = b"BSFadeNode";
        let name_offset = bytes
            .windows(type_name.len())
            .position(|window| window == type_name)
            .expect("block type name in header");
        let index_offset = name_offset + type_name.len();
        bytes[index_offset..index_offset + 2].copy_from_slice(&u16::MAX.to_le_bytes());

        let schema = NifSchema::from_generated();
        let lossless = NifReader::read(&bytes, &schema).expect("lossless unknown parse");
        let lean = NifReader::read_lean(&bytes, &schema).expect("lean unknown parse");
        assert_eq!(lean.blocks[0].type_name, "NiUnknown");
        assert_eq!(lean.blocks[0].fields, lossless.blocks[0].fields);
        assert_eq!(lean.blocks[0].remainder, lossless.blocks[0].remainder);
        assert!(!lean.blocks[0].remainder.is_empty());

        let mut header_reader = BasicReader::new(Cursor::new(bytes.as_slice()));
        let header = read_header(&mut header_reader).expect("read patched header");
        let block_end = header_reader.pos() as usize + header.block_sizes[0] as usize;
        let truncated = &bytes[..block_end - 1];
        let lossless_error = NifReader::read(truncated, &schema).unwrap_err();
        let lean_error = NifReader::read_lean(truncated, &schema).unwrap_err();
        assert_eq!(lossless_error.to_string(), lean_error.to_string());
    }

    #[test]
    fn sized_block_read_stops_at_declared_boundary_on_field_miss() {
        let schema = NifSchema::from_generated();
        let mut block = NifBlock::new(0, "NiNode");
        let mut data = Vec::new();
        data.extend_from_slice(&0i32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());

        let mut reader = BasicReader::new(Cursor::new(data.as_slice()));
        read_block_fields(
            &mut block,
            &mut reader,
            Some(data.len() as u32),
            &schema,
            0x14020007,
            12,
            130,
            &["Root".to_string()],
            NifReadOptions::full(),
        )
        .expect("sized block read should tolerate a field miss");

        assert_eq!(reader.pos(), data.len() as u64);
        assert!(matches!(
            block.get_field("Name"),
            Some(NifValue::String(name)) if name == "Root"
        ));
        assert_eq!(
            block.get_field("Num Extra Data List").map(NifValue::as_i64),
            Some(0)
        );
    }

    fn fnv_texture_set_fixture() -> (Vec<u8>, usize) {
        let mut nif = NifFile::new("fnv");
        let textures = ["a.dds", "b.dds"].map(|path| NifValue::String(path.to_string()));
        let set = nif.add_block("BSShaderTextureSet", None);
        nif.blocks[set].set_field("Num Textures", NifValue::UInt(2));
        nif.blocks[set].set_field("Textures", NifValue::Array(textures.to_vec()));
        nif.add_block("NiNode", None);
        let bytes = nif.to_bytes().expect("serialize fixture");
        let count = bytes.windows(9).position(|w| w == b"\x02\0\0\0\x05\0\0\0a").expect("Num Textures");
        (bytes, count)
    }

    fn texture_count(nif: &NifFile) -> Option<usize> {
        let set = nif.blocks.iter().find(|block| block.type_name == "BSShaderTextureSet")?;
        match set.get_field("Textures") {
            Some(NifValue::Array(items)) => Some(items.len()),
            _ => None,
        }
    }

    #[test]
    fn huge_array_count_errors_the_block_instead_of_reserving_it() {
        let (mut bytes, count) = fnv_texture_set_fixture();
        // A misaligned read: 1442862080 sized strings, ~100 GB of NifValues.
        bytes[count..count + 4].copy_from_slice(&0x5600_0000u32.to_le_bytes());
        let nif = NifReader::read(&bytes, &NifSchema::from_generated()).expect("the sized block keeps its bytes");
        assert_eq!(texture_count(&nif), None);
        assert_eq!(nif.blocks.last().map(|block| block.type_name.as_str()), Some("NiNode"));

        let mut reader = BasicReader::new(Cursor::new(vec![0u8; 8]));
        assert!(reader.read_n_bytes(usize::MAX / 2).is_err());
        assert_eq!(reader.capacity_for(usize::MAX), 8);
    }

    #[test]
    fn stale_block_size_table_reads_blocks_by_their_fields() {
        let (mut bytes, _) = fnv_texture_set_fixture();
        let schema = NifSchema::from_generated();
        let mut header_reader = BasicReader::new(Cursor::new(bytes.as_slice()));
        let header = read_header(&mut header_reader).expect("fixture header");
        let sizes: Vec<u8> = header.block_sizes.iter().flat_map(|size| size.to_le_bytes()).collect();
        let table = bytes.windows(sizes.len()).position(|w| w == sizes).expect("block size table");
        // The table lists the texture set one path short.
        let set = header.block_type_index.iter().position(|&ty| header.block_type_names[ty as usize] == "BSShaderTextureSet").unwrap();
        let table = table + 4 * set;
        bytes[table..table + 4].copy_from_slice(&(header.block_sizes[set] - 9).to_le_bytes());

        let nif = NifReader::read(&bytes, &schema).expect("read");
        assert_eq!(texture_count(&nif), Some(2));
        assert!(nif.blocks.iter().all(|block| block.type_name != "BSShaderTextureSet" || block.remainder.is_empty()));
        assert_eq!(nif.blocks.last().map(|block| block.type_name.as_str()), Some("NiNode"));
        assert_eq!(NifReader::read_lean(&bytes, &schema).map(|lean| texture_count(&lean)).ok().flatten(), Some(2));
        assert!(NifReader::read_referenced_asset_paths(Cursor::new(bytes), &schema).unwrap().is_none());
    }
}
