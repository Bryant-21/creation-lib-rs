use std::collections::HashMap;
use std::sync::LazyLock;

use crate::convert::templates::motion_properties_prototype;
use crate::error::{HavokError, HavokResult};
use crate::hkx::HkxMember;
use crate::hkx::types::HkxValue;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SourceMotion {
    pub(crate) properties: Option<MotionProperties>,
    pub(crate) source_system: usize,
    pub(crate) property_index: u16,
    pub(crate) linear_velocity: [f32; 4],
    pub(crate) angular_velocity: [f32; 4],
}

impl SourceMotion {
    pub fn in_system(mut self, system: usize) -> Self {
        self.source_system = system;
        self
    }
}

// FO76 and FO4 reflect the same version 3 hknpMotionProperties; store the named scalars losslessly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MotionProperties([u32; 20]);

static TARGET_FIELDS: LazyLock<[HkxMember; 20]> = LazyLock::new(|| {
    let HkxValue::Object(fields) = motion_properties_prototype() else {
        unreachable!()
    };
    fields
        .try_into()
        .expect("FO4 version 3 motion property fields")
});

impl MotionProperties {
    pub(crate) fn read(source: &[HkxMember]) -> Option<Self> {
        let mut words = [0; 20];
        for (word, field) in words.iter_mut().zip(TARGET_FIELDS.iter()) {
            let value = &source
                .iter()
                .find(|member| member.name == field.name)?
                .value;
            *word = match (&field.value, value) {
                (HkxValue::F32(_), HkxValue::F32(v)) if v.is_finite() => v.to_bits(),
                (HkxValue::U32(_) | HkxValue::Bool(_), HkxValue::U32(v)) => *v,
                (HkxValue::U32(_) | HkxValue::Bool(_), HkxValue::I32(v)) => *v as u32,
                (HkxValue::Bool(_), HkxValue::Bool(v)) => u32::from(*v),
                (HkxValue::I16(_), HkxValue::I16(v)) => *v as u16 as u32,
                (HkxValue::U8(_), HkxValue::U8(v)) => u32::from(*v),
                _ => return None,
            };
        }
        Some(Self(words))
    }

    pub(crate) fn to_hkx(self) -> HkxValue {
        let mut fields = TARGET_FIELDS.to_vec();
        for (field, word) in fields.iter_mut().zip(self.0) {
            field.value = match field.value {
                HkxValue::F32(_) => HkxValue::F32(f32::from_bits(word)),
                HkxValue::U32(_) | HkxValue::Bool(_) => HkxValue::U32(word),
                HkxValue::I16(_) => HkxValue::I16(word as i16),
                HkxValue::U8(_) => HkxValue::U8(word as u8),
                _ => unreachable!(),
            };
        }
        HkxValue::Object(fields)
    }
}

#[derive(Default)]
pub(super) struct MotionPropertyTable {
    pub rows: Vec<HkxValue>,
    indices: HashMap<Option<(usize, u16)>, u16>,
}

impl MotionPropertyTable {
    pub fn register(&mut self, motion: &SourceMotion) -> HavokResult<u16> {
        // Identical exclusive rows stay distinct; bodies that referenced the same source row share one world property.
        let key = motion
            .properties
            .map(|_| (motion.source_system, motion.property_index));
        if let Some(&index) = self.indices.get(&key) {
            return Ok(index);
        }
        let index = u16::try_from(self.rows.len())
            .ok()
            .filter(|id| *id != u16::MAX)
            .ok_or_else(|| HavokError::InvalidInput("too many dynamic motion properties".into()))?;
        self.rows.push(
            motion
                .properties
                .map_or_else(motion_properties_prototype, MotionProperties::to_hkx),
        );
        self.indices.insert(key, index);
        Ok(index)
    }
}
