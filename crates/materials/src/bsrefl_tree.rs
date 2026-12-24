//! Decodes a Starfield reflection stream (`BETH` chunks: `.psfx`, `REFL`/`PTCL` subrecords) into a JSON tree
//! using the stream's own class table.
//!
//! Layout (docs/RE/starfield_particles.md): `BETH` (version 4, chunk count), `STRT` (zero-terminated names, referenced
//! by byte offset; `0xFFFFFF01..` are the built-in types), `TYPE` (class count) then that many `CLAS` chunks, then one
//! `OBJT`/`DIFF` per root object. Lists, maps and user classes read their payload from the next `LIST`/`MAPC`/`USER`/`USRD`
//! chunk. `DIFF` and `USRD` payloads carry `i16` field indices, ended by a negative one.
//! Output: a `<ref>` adds `"$type"`, a map is an array of `[key, value]` pairs.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::error::{MaterialError, Result};

const BUILTIN: [&str; 18] = [
    "null", "String", "List", "Map", "<ref>", "Unknown_-250", "Unknown_-249", "int8_t", "uint8_t", "int16_t", "uint16_t", "int32_t",
    "uint32_t", "int64_t", "uint64_t", "bool", "float", "double",
];
const BUILTIN_BASE: u32 = 0xFFFF_FF01;
const USER_CLASS: u16 = 4;

struct Class {
    flags: u16,
    fields: Vec<(String, String)>,
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.data.len()).ok_or_else(|| MaterialError::invalid("reflection chunk ends early"))?;
        let bytes = &self.data[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().unwrap())
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }
}

struct Decoder<'a> {
    strings: HashMap<u32, &'a str>,
    classes: HashMap<String, Class>,
    chunks: Vec<([u8; 4], &'a [u8])>,
    next: usize,
}

impl<'a> Decoder<'a> {
    fn name(&self, offset: u32) -> Result<String> {
        if offset >= BUILTIN_BASE {
            return BUILTIN.get((offset - BUILTIN_BASE) as usize).map(|s| s.to_string()).ok_or_else(|| MaterialError::invalid(format!("unknown built-in type {offset:#x}")));
        }
        self.strings.get(&offset).map(|s| s.to_string()).ok_or_else(|| MaterialError::invalid(format!("no string at offset {offset}")))
    }

    fn chunk(&mut self, kinds: &[&[u8; 4]]) -> Result<([u8; 4], Reader<'a>)> {
        let (kind, data) = *self.chunks.get(self.next).ok_or_else(|| MaterialError::invalid("reflection stream ran out of chunks"))?;
        if !kinds.iter().any(|k| **k == kind) {
            return Err(MaterialError::invalid(format!("expected {:?} chunk, found {:?}", kinds.iter().map(|k| String::from_utf8_lossy(*k)).collect::<Vec<_>>(), String::from_utf8_lossy(&kind))));
        }
        self.next += 1;
        Ok((kind, Reader { data, pos: 0 }))
    }

    fn item(&mut self, r: &mut Reader<'a>, ty: &str, diff: bool) -> Result<Value> {
        Ok(match ty {
            "null" => Value::Null,
            "String" => {
                let n = r.u16()? as usize;
                let raw = r.take(n)?;
                let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                Value::String(String::from_utf8_lossy(&raw[..end]).into_owned())
            }
            "List" => {
                let (_, mut list) = self.chunk(&[b"LIST"])?;
                let element = self.name(list.u32()?)?;
                let n = list.u32()?;
                Value::Array((0..n).map(|_| self.item(&mut list, &element, diff)).collect::<Result<_>>()?)
            }
            "Map" => {
                let (_, mut map) = self.chunk(&[b"MAPC"])?;
                let (key, value) = (self.name(map.u32()?)?, self.name(map.u32()?)?);
                let n = map.u32()?;
                // `n` comes from the file, so cap the reservation by what the chunk can hold.
                let mut pairs = Vec::with_capacity((n as usize).min(map.remaining()));
                for _ in 0..n {
                    let k = self.item(&mut map, &key, diff)?;
                    pairs.push(json!([k, self.item(&mut map, &value, diff)?]));
                }
                Value::Array(pairs)
            }
            "<ref>" => {
                let target = self.name(r.u32()?)?;
                if target == "null" {
                    return Ok(Value::Null);
                }
                match self.item(r, &target, diff)? {
                    Value::Object(mut o) => {
                        o.insert("$type".into(), Value::String(target));
                        Value::Object(o)
                    }
                    other => json!({"$type": target, "Value": other}),
                }
            }
            "int8_t" => json!(r.array::<1>()?[0] as i8),
            "uint8_t" => json!(r.array::<1>()?[0]),
            "int16_t" => json!(i16::from_le_bytes(r.array()?)),
            "uint16_t" => json!(r.u16()?),
            "int32_t" => json!(i32::from_le_bytes(r.array()?)),
            "uint32_t" => json!(r.u32()?),
            "int64_t" => json!(i64::from_le_bytes(r.array()?)),
            "uint64_t" => json!(u64::from_le_bytes(r.array()?)),
            "bool" => json!(r.array::<1>()?[0] != 0),
            "float" => json!(f32::from_le_bytes(r.array()?)),
            "double" => json!(f64::from_le_bytes(r.array()?)),
            class => {
                let flags = self.classes.get(class).ok_or_else(|| MaterialError::invalid(format!("undeclared class {class}")))?.flags;
                if flags & USER_CLASS == 0 {
                    return self.fields(r, class, diff);
                }
                let (kind, mut user) = self.chunk(&[b"USER", b"USRD"])?;
                let _class = user.u32()?;
                let payload = self.name(user.u32()?)?;
                if payload == class { self.fields(&mut user, class, &kind == b"USRD")? } else { self.item(&mut user, &payload, &kind == b"USRD")? }
            }
        })
    }

    fn fields(&mut self, r: &mut Reader<'a>, class: &str, diff: bool) -> Result<Value> {
        let fields = self.classes[class].fields.clone();
        let mut out = Map::new();
        if diff {
            loop {
                let index = r.u16()? as i16;
                if index < 0 {
                    break;
                }
                let (name, ty) = fields.get(index as usize).ok_or_else(|| MaterialError::invalid(format!("{class} has no field {index}")))?;
                out.insert(name.clone(), self.item(r, ty, diff)?);
            }
        } else {
            for (name, ty) in &fields {
                out.insert(name.clone(), self.item(r, ty, diff)?);
            }
        }
        Ok(Value::Object(out))
    }
}

pub fn decode(data: &[u8]) -> Result<Vec<(String, Value)>> {
    if data.len() < 16 || &data[..4] != b"BETH" {
        return Err(MaterialError::invalid("not a BETH reflection stream"));
    }
    let mut r = Reader { data, pos: 8 };
    if !(2..=4).contains(&r.u32()?) {
        return Err(MaterialError::invalid("unsupported reflection stream version"));
    }
    let _count = r.u32()?;
    let mut chunks = Vec::new();
    while r.pos < data.len() {
        let kind = r.array::<4>()?;
        let size = r.u32()? as usize;
        chunks.push((kind, r.take(size)?));
    }
    let (kind, strt) = *chunks.first().ok_or_else(|| MaterialError::invalid("empty reflection stream"))?;
    if &kind != b"STRT" {
        return Err(MaterialError::invalid("reflection stream has no string table"));
    }
    let mut strings = HashMap::new();
    let mut at = 0usize;
    for s in strt.split(|&b| b == 0) {
        if at < strt.len() {
            strings.insert(at as u32, std::str::from_utf8(s).map_err(|_| MaterialError::invalid("non-UTF-8 reflection name"))?);
        }
        at += s.len() + 1;
    }
    let mut d = Decoder { strings, classes: HashMap::new(), chunks, next: 1 };
    let mut objects = Vec::new();
    while d.next < d.chunks.len() {
        let (kind, mut r) = d.chunk(&[b"TYPE", b"OBJT", b"DIFF"])?;
        if &kind == b"TYPE" {
            for _ in 0..r.u32()? {
                let (_, mut c) = d.chunk(&[b"CLAS"])?;
                let name = d.name(c.u32()?)?;
                let _version = c.u32()?;
                let flags = c.u16()?;
                let n = c.u16()?;
                let mut fields = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let (field, ty) = (d.name(c.u32()?)?, d.name(c.u32()?)?);
                    let _offset_size = c.u32()?;
                    fields.push((field, ty));
                }
                d.classes.insert(name, Class { flags, fields });
            }
            continue;
        }
        let class = d.name(r.u32()?)?;
        let value = d.item(&mut r, &class, &kind == b"DIFF")?;
        objects.push((class, value));
    }
    Ok(objects)
}

/// Reads the JSON form Bethesda's tools write into the [`decode`] shape. Leaves stay strings.
pub fn from_json_form(value: &Value) -> Value {
    let Value::Object(o) = value else { return value.clone() };
    let ty = o.get("Type").and_then(Value::as_str);
    let data = o.get("Data");
    match (ty, data) {
        (Some("<collection>"), data) => {
            let items = data.and_then(Value::as_array).cloned().unwrap_or_default();
            let pairs = o.get("ElementType").and_then(Value::as_str) == Some("StdMapType::Pair");
            Value::Array(
                items
                    .iter()
                    .map(|item| {
                        let item = from_json_form(item);
                        if pairs { json!([item.get("Key").cloned().unwrap_or(Value::Null), item.get("Value").cloned().unwrap_or(Value::Null)]) } else { item }
                    })
                    .collect(),
            )
        }
        (Some("<ref>"), Some(inner)) => match from_json_form(inner) {
            Value::Object(mut x) => {
                if let Some(t) = inner.get("Type").and_then(Value::as_str) {
                    x.insert("$type".into(), Value::String(t.into()));
                }
                Value::Object(x)
            }
            other => other,
        },
        (Some(_), Some(Value::Object(fields))) => Value::Object(fields.iter().map(|(k, v)| (k.clone(), from_json_form(v))).collect()),
        (Some(_), Some(other)) => from_json_form(other),
        (Some(_), None) => Value::Null,
        (None, _) => Value::Object(o.iter().map(|(k, v)| (k.clone(), from_json_form(v))).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = kind.to_vec();
        v.extend((body.len() as u32).to_le_bytes());
        v.extend(body);
        v
    }

    #[test]
    fn decodes_classes_lists_refs_and_diffs() {
        // STRT: 0 "Root", 5 "Name", 10 "Items", 16 "Inner", 22 "X"
        let strt = b"Root\0Name\0Items\0Inner\0X\0";
        let string = 0xFFFF_FF02u32;
        let list = 0xFFFF_FF03u32;
        let reference = 0xFFFF_FF05u32;
        let float = 0xFFFF_FF11u32;
        let mut root = Vec::new();
        root.extend(0u32.to_le_bytes());
        root.extend(0u32.to_le_bytes());
        root.extend(0u16.to_le_bytes());
        root.extend(2u16.to_le_bytes());
        for (name, ty) in [(5u32, string), (10, list)] {
            root.extend(name.to_le_bytes());
            root.extend(ty.to_le_bytes());
            root.extend(0u32.to_le_bytes());
        }
        let mut inner = Vec::new();
        for v in [16u32, 0, 0] {
            inner.extend(v.to_le_bytes());
        }
        inner[8..10].copy_from_slice(&0u16.to_le_bytes());
        inner[10..12].copy_from_slice(&1u16.to_le_bytes());
        inner.extend(22u32.to_le_bytes());
        inner.extend(float.to_le_bytes());
        inner.extend(0u32.to_le_bytes());

        let mut obj = 0u32.to_le_bytes().to_vec();
        obj.extend(3u16.to_le_bytes());
        obj.extend(b"ab\0");
        let mut items = reference.to_le_bytes().to_vec();
        items.extend(1u32.to_le_bytes());
        items.extend(16u32.to_le_bytes());
        items.extend(2.5f32.to_le_bytes());
        let mut diff = 0u32.to_le_bytes().to_vec();
        diff.extend(0u16.to_le_bytes());
        diff.extend(2u16.to_le_bytes());
        diff.extend(b"z\0");
        diff.extend((-1i16).to_le_bytes());

        let mut data = b"BETH".to_vec();
        data.extend(8u32.to_le_bytes());
        data.extend(4u32.to_le_bytes());
        data.extend(8u32.to_le_bytes());
        for c in [chunk(b"STRT", strt), chunk(b"TYPE", &2u32.to_le_bytes()), chunk(b"CLAS", &root), chunk(b"CLAS", &inner), chunk(b"OBJT", &obj), chunk(b"LIST", &items), chunk(b"DIFF", &diff)] {
            data.extend(c);
        }
        let objects = decode(&data).unwrap();
        assert_eq!(objects[0], ("Root".into(), json!({"Name": "ab", "Items": [{"X": 2.5, "$type": "Inner"}]})));
        assert_eq!(objects[1].1, json!({"Name": "z"}));
    }

    #[test]
    fn huge_map_count_in_a_short_chunk_is_an_error_not_an_allocation_abort() {
        // STRT: 0 "Root", 5 "M"
        let strt = b"Root\0M\0";
        let (map, uint32) = (0xFFFF_FF04u32, 0xFFFF_FF0Du32);
        let mut root = Vec::new();
        for v in [0u32, 0] {
            root.extend(v.to_le_bytes());
        }
        root.extend(0u16.to_le_bytes());
        root.extend(1u16.to_le_bytes());
        for v in [5u32, map, 0] {
            root.extend(v.to_le_bytes());
        }
        let mut mapc = uint32.to_le_bytes().to_vec();
        mapc.extend(uint32.to_le_bytes());
        mapc.extend(u32::MAX.to_le_bytes());
        let mut data = b"BETH".to_vec();
        for v in [8u32, 4, 4] {
            data.extend(v.to_le_bytes());
        }
        for c in [chunk(b"STRT", strt), chunk(b"TYPE", &1u32.to_le_bytes()), chunk(b"CLAS", &root), chunk(b"OBJT", &0u32.to_le_bytes()), chunk(b"MAPC", &mapc)] {
            data.extend(c);
        }
        let err = decode(&data).unwrap_err();
        assert!(err.to_string().contains("ends early"), "{err}");
    }

    #[test]
    fn json_form_unwraps_collections_maps_and_refs() {
        let v = json!({"Data": {"A": {"Data": [{"Data": {"Key": "k", "Value": {"Data": {"Data": {"X": "1"}, "Type": "T"}, "Type": "<ref>"}}, "Type": "StdMapType::Pair"}], "ElementType": "StdMapType::Pair", "Type": "<collection>"}, "B": "2"}, "Type": "Root"});
        assert_eq!(from_json_form(&v), json!({"A": [["k", {"X": "1", "$type": "T"}]], "B": "2"}));
    }

}
