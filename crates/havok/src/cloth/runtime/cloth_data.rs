use crate::hkx::HkxFile;

use super::base::ClothObjectRef;
use super::sim_cloth_data::SimClothData;

pub struct ClothData<'a> {
    inner: ClothObjectRef<'a>,
}

impl<'a> ClothData<'a> {
    pub fn new(inner: ClothObjectRef<'a>) -> Self {
        Self { inner }
    }

    /// `None` when the file has no `hclClothData`, e.g. an animation HKX.
    pub fn from_hkx_file(file: &'a HkxFile) -> Option<Self> {
        file.objects()
            .iter()
            .find(|obj| obj.class_name == "hclClothData")
            .map(|obj| Self::new(ClothObjectRef::new(obj, file)))
    }

    pub fn name(&self) -> &str {
        self.inner.get_string("name").unwrap_or("")
    }

    pub fn sim_cloth_datas(&self) -> Vec<SimClothData<'a>> {
        self.inner
            .resolve_ptr_array("simClothDatas")
            .into_iter()
            .map(SimClothData::new)
            .collect()
    }

    pub fn cloth_states(&self) -> Vec<ClothObjectRef<'a>> {
        self.inner.resolve_ptr_array("clothStateDatas")
    }

    pub fn operators(&self) -> Vec<ClothObjectRef<'a>> {
        self.inner.resolve_ptr_array("operators")
    }

    pub fn buffer_definitions(&self) -> Vec<ClothObjectRef<'a>> {
        self.inner.resolve_ptr_array("bufferDefinitions")
    }

    pub fn transform_set_definitions(&self) -> Vec<ClothObjectRef<'a>> {
        self.inner.resolve_ptr_array("transformSetDefinitions")
    }

    pub fn as_ref(&self) -> ClothObjectRef<'a> {
        self.inner
    }
}
