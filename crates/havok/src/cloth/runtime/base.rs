// Borrowed read-only views over cloth HKX objects. Mutation goes through `ClothEditor`, which resolves refs with
// `resolve_ref`.

use crate::hkx::types::HkxValue;
use crate::hkx::{HkxFile, HkxMember, HkxObject};

#[derive(Clone, Copy)]
pub struct ClothObjectRef<'a> {
    pub(crate) obj: &'a HkxObject,
    pub(crate) file: &'a HkxFile,
}

impl<'a> ClothObjectRef<'a> {
    pub fn new(obj: &'a HkxObject, file: &'a HkxFile) -> Self {
        Self { obj, file }
    }

    pub fn class_name(&self) -> &str {
        &self.obj.class_name
    }

    pub fn has_member(&self, name: &str) -> bool {
        self.obj.members.iter().any(|m| m.name == name)
    }

    pub fn get_member(&self, name: &str) -> Option<&'a HkxMember> {
        self.obj.members.iter().find(|m| m.name == name)
    }

    pub fn get_string(&self, name: &str) -> Option<&str> {
        match &self.get_member(name)?.value {
            HkxValue::String { value, .. } => Some(value.as_str()),
            _ => None,
        }
    }

    pub fn get_int(&self, name: &str) -> Option<i64> {
        match &self.get_member(name)?.value {
            HkxValue::I8(v) => Some(i64::from(*v)),
            HkxValue::U8(v) => Some(i64::from(*v)),
            HkxValue::I16(v) => Some(i64::from(*v)),
            HkxValue::U16(v) => Some(i64::from(*v)),
            HkxValue::I32(v) => Some(i64::from(*v)),
            HkxValue::U32(v) => Some(i64::from(*v)),
            HkxValue::I64(v) => Some(*v),
            HkxValue::U64(v) => Some(*v as i64),
            _ => None,
        }
    }

    pub fn get_float(&self, name: &str) -> Option<f32> {
        match &self.get_member(name)?.value {
            HkxValue::F32(v) => Some(*v),
            _ => None,
        }
    }

    pub fn get_bool(&self, name: &str) -> Option<bool> {
        match &self.get_member(name)?.value {
            HkxValue::Bool(v) => Some(*v),
            _ => None,
        }
    }

    pub fn get_array(&self, name: &str) -> &'a [HkxValue] {
        match self.get_member(name).map(|m| &m.value) {
            Some(HkxValue::Array(items)) => items.as_slice(),
            _ => &[],
        }
    }

    /// Pointers are stored as `HkxValue::Pointer(Some(index))`, where `index` is the target's position in
    /// `file.objects()`.
    pub fn resolve_ptr(&self, ptr: &HkxValue) -> Option<ClothObjectRef<'a>> {
        if let HkxValue::Pointer(Some(index)) = ptr {
            self.file.objects().get(*index).map(|obj| ClothObjectRef {
                obj,
                file: self.file,
            })
        } else {
            None
        }
    }

    pub fn resolve_ptr_array(&self, name: &str) -> Vec<ClothObjectRef<'a>> {
        self.get_array(name)
            .iter()
            .filter_map(|v| self.resolve_ptr(v))
            .collect()
    }
}

/// Free function so it works while `&mut HkxFile` is held, with no `ClothObjectRef` borrow.
pub fn resolve_ref<'a>(file: &'a HkxFile, ptr: &HkxValue) -> Option<&'a HkxObject> {
    if let HkxValue::Pointer(Some(index)) = ptr {
        file.objects().get(*index)
    } else {
        None
    }
}
