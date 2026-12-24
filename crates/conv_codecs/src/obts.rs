//! Object-mod templates: OBTS (WEAP/ARMO/NPC_/... template items) and OMOD `DATA`, which share the include and property
//! rows. Layouts are identical in FO4, FO76 and Starfield except that Starfield OMOD DATA names its target with an
//! instance-data string where FO4 has a form type. FO76 reuses the property `step` slot as a curve-table FormID, so it
//! stays raw. Skyrim/FO3/FNV have neither subrecord.

use crate::io::{Put, Reader};
use crate::{Codec, Game};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Include {
    pub omod: u32,
    pub attach_point_index: u8,
    pub optional: u8,
    pub dont_use_all: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Property {
    /// 0 Int, 1 Float, 2 Bool, 4 FormID+Int, 5 Enum, 6 FormID+Float.
    pub value_type: u8,
    pub unused1: [u8; 3],
    pub function_type: u8,
    pub unused2: [u8; 3],
    /// Low half of the property id; Starfield ids are four-character codes
    /// (`WKEY`) spanning `property` and `unused3`, see [`Property::property_code`].
    pub property: u16,
    pub unused3: [u8; 2],
    pub value1: u32,
    pub value2: u32,
    /// f32 step (FO4) or curve-table FormID (FO76), raw bits.
    pub step: u32,
}

impl Property {
    /// `value1` holds a FormID (xEdit `wbOMODDataPropertyValue1Decider`).
    pub fn value1_is_form_id(&self) -> bool {
        matches!(self.value_type, 4 | 6)
    }

    pub fn property_code(&self) -> u32 {
        u32::from(self.property) | u32::from(u16::from_le_bytes(self.unused3)) << 16
    }
}

fn read_include(r: &mut Reader) -> Option<Include> {
    Some(Include {
        omod: r.u32()?,
        attach_point_index: r.u8()?,
        optional: r.u8()?,
        dont_use_all: r.u8()?,
    })
}

fn write_include(out: &mut Vec<u8>, i: &Include) {
    i.omod.put(out);
    i.attach_point_index.put(out);
    i.optional.put(out);
    i.dont_use_all.put(out);
}

fn read_property(r: &mut Reader) -> Option<Property> {
    Some(Property {
        value_type: r.u8()?,
        unused1: r.array()?,
        function_type: r.u8()?,
        unused2: r.array()?,
        property: r.u16()?,
        unused3: r.array()?,
        value1: r.u32()?,
        value2: r.u32()?,
        step: r.u32()?,
    })
}

fn write_property(out: &mut Vec<u8>, p: &Property) {
    p.value_type.put(out);
    p.unused1.put(out);
    p.function_type.put(out);
    p.unused2.put(out);
    p.property.put(out);
    p.unused3.put(out);
    p.value1.put(out);
    p.value2.put(out);
    p.step.put(out);
}

fn read_rows<'a, T>(
    r: &mut Reader<'a>,
    count: usize,
    row: usize,
    read: impl Fn(&mut Reader<'a>) -> Option<T>,
) -> Option<Vec<T>> {
    let count = r.count(count, row)?;
    (0..count).map(|_| read(r)).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Obts {
    pub level_min: u8,
    pub unknown1: u8,
    pub level_max: u8,
    pub unknown2: u8,
    pub parent_combination_index: i16,
    pub default: u8,
    pub keywords: Vec<u32>,
    pub min_level_for_ranks: u8,
    pub alt_levels_per_tier: u8,
    pub includes: Vec<Include>,
    pub properties: Vec<Property>,
}

impl Codec for Obts {
    type Ctx = ();

    fn parse(data: &[u8], _: ()) -> Option<Self> {
        let mut r = Reader::new(data);
        let include_count = r.u32()? as usize;
        let property_count = r.u32()? as usize;
        let level_min = r.u8()?;
        let unknown1 = r.u8()?;
        let level_max = r.u8()?;
        let unknown2 = r.u8()?;
        let parent_combination_index = r.i16()?;
        let default = r.u8()?;
        let keyword_count = r.u8()? as usize;
        let keywords = read_rows(&mut r, keyword_count, 4, Reader::u32)?;
        let min_level_for_ranks = r.u8()?;
        let alt_levels_per_tier = r.u8()?;
        let includes = read_rows(&mut r, include_count, 7, read_include)?;
        let properties = read_rows(&mut r, property_count, 24, read_property)?;
        r.is_empty().then_some(Self {
            level_min,
            unknown1,
            level_max,
            unknown2,
            parent_combination_index,
            default,
            keywords,
            min_level_for_ranks,
            alt_levels_per_tier,
            includes,
            properties,
        })
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        (self.includes.len() as u32).put(out);
        (self.properties.len() as u32).put(out);
        self.level_min.put(out);
        self.unknown1.put(out);
        self.level_max.put(out);
        self.unknown2.put(out);
        self.parent_combination_index.put(out);
        self.default.put(out);
        (self.keywords.len() as u8).put(out);
        self.keywords.iter().for_each(|k| k.put(out));
        self.min_level_for_ranks.put(out);
        self.alt_levels_per_tier.put(out);
        self.includes.iter().for_each(|i| write_include(out, i));
        self.properties.iter().for_each(|p| write_property(out, p));
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum OmodTarget {
    /// FO4/FO76: target record signature as a little-endian u32.
    FormType(u32),
    /// Starfield: u32-length-prefixed, NUL-terminated instance-data class name (`TESObjectWEAP_InstanceData`), stored
    /// without the NUL.
    InstanceData(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct OmodData {
    pub unknown_bool1: u8,
    pub unknown_bool2: u8,
    pub target: OmodTarget,
    pub max_rank: u8,
    pub level_tier_scaled_offset: u8,
    pub attach_point: u32,
    pub attach_parent_slots: Vec<u32>,
    /// (Value 1, Value 2) pairs; xEdit calls Starfield's (always empty) count `Unknown`.
    pub items: Vec<(u32, u32)>,
    pub includes: Vec<Include>,
    pub properties: Vec<Property>,
}

impl Codec for OmodData {
    type Ctx = Game;

    fn parse(data: &[u8], game: Game) -> Option<Self> {
        let mut r = Reader::new(data);
        let include_count = r.u32()? as usize;
        let property_count = r.u32()? as usize;
        let unknown_bool1 = r.u8()?;
        let unknown_bool2 = r.u8()?;
        let target = match game {
            Game::Fo4 | Game::Fo76 => OmodTarget::FormType(r.u32()?),
            Game::Starfield => {
                let len = r.u32()? as usize;
                let name = r.bytes(len)?.strip_suffix(&[0])?;
                OmodTarget::InstanceData(name.to_vec())
            }
            Game::SkyrimSe | Game::Fo3 | Game::Fnv => return None,
        };
        let max_rank = r.u8()?;
        let level_tier_scaled_offset = r.u8()?;
        let attach_point = r.u32()?;
        let slot_count = r.u32()? as usize;
        let attach_parent_slots = read_rows(&mut r, slot_count, 4, Reader::u32)?;
        let item_count = r.u32()? as usize;
        let items = read_rows(&mut r, item_count, 8, |r| Some((r.u32()?, r.u32()?)))?;
        let includes = read_rows(&mut r, include_count, 7, read_include)?;
        let properties = read_rows(&mut r, property_count, 24, read_property)?;
        r.is_empty().then_some(Self {
            unknown_bool1,
            unknown_bool2,
            target,
            max_rank,
            level_tier_scaled_offset,
            attach_point,
            attach_parent_slots,
            items,
            includes,
            properties,
        })
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        (self.includes.len() as u32).put(out);
        (self.properties.len() as u32).put(out);
        self.unknown_bool1.put(out);
        self.unknown_bool2.put(out);
        match &self.target {
            OmodTarget::FormType(form_type) => form_type.put(out),
            OmodTarget::InstanceData(name) => {
                (name.len() as u32 + 1).put(out);
                out.extend_from_slice(name);
                out.push(0);
            }
        }
        self.max_rank.put(out);
        self.level_tier_scaled_offset.put(out);
        self.attach_point.put(out);
        (self.attach_parent_slots.len() as u32).put(out);
        self.attach_parent_slots.iter().for_each(|s| s.put(out));
        (self.items.len() as u32).put(out);
        for (a, b) in &self.items {
            a.put(out);
            b.put(out);
        }
        self.includes.iter().for_each(|i| write_include(out, i));
        self.properties.iter().for_each(|p| write_property(out, p));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RoundTrip, round_trip};

    fn property_row(value_type: u8, property: u16, v1: u32) -> Vec<u8> {
        let mut b = vec![value_type, 0, 0, 0, 1, 0, 0, 0];
        property.put(&mut b);
        b.extend_from_slice(&[0, 0]);
        v1.put(&mut b);
        0u32.put(&mut b);
        1.0f32.put(&mut b);
        b
    }

    #[test]
    fn obts_round_trip() {
        let mut b = Vec::new();
        1u32.put(&mut b);
        1u32.put(&mut b);
        b.extend_from_slice(&[1, 0, 50, 0]);
        (-1i16).put(&mut b);
        b.extend_from_slice(&[1, 2]);
        0x0001_0001u32.put(&mut b);
        0x0001_0002u32.put(&mut b);
        b.extend_from_slice(&[0, 0]);
        b.extend_from_slice(&[0x10, 0x20, 0, 0, 3, 1, 0]);
        b.extend(property_row(4, 89, 0x0002_0000));
        assert_eq!(round_trip::<Obts>(&b, ()), RoundTrip::Exact);
        let obts = Obts::parse(&b, ()).unwrap();
        assert_eq!(obts.keywords.len(), 2);
        assert!(obts.properties[0].value1_is_form_id());
        b.push(0);
        assert_eq!(round_trip::<Obts>(&b, ()), RoundTrip::ParseFailed);
    }

    #[test]
    fn omod_data_round_trip() {
        let mut b = Vec::new();
        0u32.put(&mut b);
        1u32.put(&mut b);
        b.extend_from_slice(&[0, 1]);
        b.extend_from_slice(b"WEAP");
        b.extend_from_slice(&[0, 0]);
        0x0001_2345u32.put(&mut b);
        1u32.put(&mut b);
        0x0004_0000u32.put(&mut b);
        1u32.put(&mut b);
        7u32.put(&mut b);
        8u32.put(&mut b);
        b.extend(property_row(1, 5, 0));
        assert_eq!(round_trip::<OmodData>(&b, Game::Fo4), RoundTrip::Exact);
        let data = OmodData::parse(&b, Game::Fo4).unwrap();
        assert_eq!(
            data.target,
            OmodTarget::FormType(u32::from_le_bytes(*b"WEAP"))
        );
        assert_eq!(data.items, vec![(7, 8)]);
    }

    /// Shape of Starfield SFBGS003.esm OMOD FD006C1E.
    #[test]
    fn starfield_omod_data_names_instance_data() {
        let mut b = Vec::new();
        0u32.put(&mut b);
        1u32.put(&mut b);
        b.extend_from_slice(&[0, 0]);
        27u32.put(&mut b);
        b.extend_from_slice(b"TESObjectWEAP_InstanceData\0");
        b.extend_from_slice(&[0, 0]);
        0x0009_D13Cu32.put(&mut b);
        0u32.put(&mut b);
        0u32.put(&mut b);
        let mut row = property_row(4, 0, 0x0037_4EFA);
        row[8..12].copy_from_slice(b"WKEY");
        b.extend(row);
        assert_eq!(
            round_trip::<OmodData>(&b, Game::Starfield),
            RoundTrip::Exact
        );
        let data = OmodData::parse(&b, Game::Starfield).unwrap();
        assert_eq!(
            data.target,
            OmodTarget::InstanceData(b"TESObjectWEAP_InstanceData".to_vec())
        );
        assert_eq!(
            data.properties[0].property_code(),
            u32::from_le_bytes(*b"WKEY")
        );
        assert_eq!(
            round_trip::<OmodData>(&b, Game::Fo4),
            RoundTrip::ParseFailed
        );
    }
}
