use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::cdb::{
    self, CdbPayload, ClassDefPayload, ComponentBlobPayload, FieldDefPayload, ResourceId,
};
use crate::ce2::{self, Ce2MaterialPayload};
use crate::error::{MaterialError, Result};
use crate::string_table::STRING_TABLE;

const PROJECTABLE_COMPONENTS: &[&str] = &[
    "BSMaterial::LayerID",
    "BSMaterial::TextureSetID",
    "BSMaterial::MaterialID",
    "BSMaterial::BlenderID",
    "BSMaterial::UVStreamID",
    "BSMaterial::LODMaterialID",
    "BSMaterial::MRTextureFile",
    "BSMaterial::Scale",
    "BSMaterial::AlphaSettingsComponent",
    "BSMaterial::EmissiveSettingsComponent",
    "BSMaterial::LayeredEmissivityComponent",
    "BSComponentDB::CTName",
];

const PROJECTABLE_PRIMITIVE_TYPES: &[&str] = &[
    "string",
    "int8",
    "uint8",
    "int16",
    "uint16",
    "int32",
    "uint32",
    "int64",
    "uint64",
    "bool",
    "float",
    "double",
    "bscomponentdb2::id",
];

pub fn field_name(field: &FieldDefPayload) -> &'static str {
    STRING_TABLE
        .get(field.name_index as usize)
        .copied()
        .unwrap_or("<unknown>")
}

pub fn field_type_name(field: &FieldDefPayload) -> &'static str {
    STRING_TABLE
        .get(field.type_index as usize)
        .copied()
        .unwrap_or("<unknown>")
}

pub fn class_is_user(class_def: &ClassDefPayload) -> bool {
    class_def.class_flags & 4 != 0
}

pub fn component_type(blob: &ComponentBlobPayload) -> u32 {
    (blob.key >> 16) & 0xFFFF
}

pub fn component_index(blob: &ComponentBlobPayload) -> u32 {
    blob.key & 0xFFFF
}

pub struct MaterialsCdb {
    payload: CdbPayload,
    class_defs: HashMap<String, usize>,
    by_db_id: ce2::ObjectIndex,
    by_persistent_id: HashMap<ResourceId, usize>,
    paths: HashMap<u32, String>,
}

impl MaterialsCdb {
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        Ok(Self::from_payload(cdb::parse_cdb(data)?))
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let bytes = source_vfs::read(path.as_ref())
            .map_err(|e| MaterialError::runtime(format!("{}: {e}", path.as_ref().display())))?;
        Self::from_bytes(&bytes)
    }

    pub fn from_payload(payload: CdbPayload) -> Self {
        let class_defs = payload
            .class_defs
            .iter()
            .enumerate()
            .map(|(i, c)| (c.class_name.clone(), i))
            .collect();
        let by_db_id = ce2::ObjectIndex::new(&payload);
        let mut by_persistent_id = HashMap::new();
        for (i, obj) in payload.objects.iter().enumerate() {
            let rid = obj.persistent_id;
            if rid.dir != 0 || rid.file != 0 || rid.ext != 0 {
                by_persistent_id.insert(rid, i);
            }
        }
        Self {
            payload,
            class_defs,
            by_db_id,
            by_persistent_id,
            paths: HashMap::new(),
        }
    }

    pub fn payload(&self) -> &CdbPayload {
        &self.payload
    }

    pub fn class_def(&self, name: &str) -> Option<&ClassDefPayload> {
        self.class_defs.get(name).map(|&i| &self.payload.class_defs[i])
    }

    pub fn lookup_by_path(&self, mat_path: &str) -> Option<&cdb::MaterialObjectPayload> {
        self.by_persistent_id
            .get(&cdb::resource_id_from_path(mat_path))
            .map(|&i| &self.payload.objects[i])
    }

    pub fn set_path(&mut self, db_id: u32, path: &str) {
        self.paths.insert(db_id, path.to_owned());
    }

    pub fn list_materials(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .by_persistent_id
            .values()
            .filter_map(|&i| self.paths.get(&self.payload.objects[i].db_id))
            .filter(|p| !p.is_empty())
            .cloned()
            .collect();
        out.sort();
        out
    }

    /// `Ok(None)` when the path is unknown or projection yields nothing;
    /// `Err` when the subtree uses components the native walker cannot handle.
    pub fn get_ce2_material(&mut self, mat_path: &str) -> Result<Option<Ce2MaterialPayload>> {
        let Some(db_id) = self.lookup_by_path(mat_path).map(|o| o.db_id) else {
            return Ok(None);
        };
        if let Some(reason) = self.unsupported_projection_reason(db_id) {
            return Err(MaterialError::runtime(format!(
                "unsupported native CDB projection for {mat_path}: {reason}"
            )));
        }
        let payload = ce2::project_indexed(&self.payload, &self.by_db_id, db_id);
        if let Some(p) = &payload
            && !p.object_path.is_empty()
            && !self.paths.contains_key(&db_id)
        {
            self.paths.insert(db_id, p.object_path.clone());
        }
        Ok(payload)
    }

    pub fn unsupported_projection_reason(&self, root_db_id: u32) -> Option<String> {
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for obj in &self.payload.objects {
            if let Some(parent) = obj.parent_db_id
                && self.by_db_id.0.contains_key(&parent)
            {
                children.entry(parent).or_default().push(obj.db_id);
            }
        }
        self.walk_reason(root_db_id, &children, &mut HashSet::new())
    }

    fn walk_reason(
        &self,
        db_id: u32,
        children: &HashMap<u32, Vec<u32>>,
        visiting: &mut HashSet<u32>,
    ) -> Option<String> {
        if !visiting.insert(db_id) {
            return None;
        }
        let obj = &self.payload.objects[*self.by_db_id.0.get(&db_id)?];
        for blob in &obj.components {
            if let Some(reason) = self.component_reason(blob) {
                return Some(reason);
            }
        }
        for child in children.get(&db_id).into_iter().flatten() {
            if let Some(reason) = self.walk_reason(*child, children, visiting) {
                return Some(reason);
            }
        }
        None
    }

    fn component_reason(&self, blob: &ComponentBlobPayload) -> Option<String> {
        if !PROJECTABLE_COMPONENTS.contains(&blob.class_name.as_str()) {
            return None;
        }
        match self.class_def(&blob.class_name) {
            None => Some(format!("{} has no class definition", blob.class_name)),
            Some(def) => self.class_reason(def, &mut HashSet::new()),
        }
    }

    fn class_reason(&self, def: &ClassDefPayload, seen: &mut HashSet<String>) -> Option<String> {
        if class_is_user(def) {
            return Some(format!("{} is a user class", def.class_name));
        }
        if !seen.insert(def.class_name.clone()) {
            return None;
        }
        for field in &def.fields {
            let type_name = field_type_name(field);
            let lower = type_name.to_lowercase();
            if PROJECTABLE_PRIMITIVE_TYPES.contains(&lower.as_str()) {
                continue;
            }
            if matches!(lower.as_str(), "list" | "map" | "ref") {
                return Some(format!(
                    "{}.{} uses unsupported {type_name}",
                    def.class_name,
                    field_name(field)
                ));
            }
            let Some(nested) = self.class_def(type_name) else {
                return Some(format!(
                    "{}.{} uses unknown type {type_name}",
                    def.class_name,
                    field_name(field)
                ));
            };
            if let Some(reason) = self.class_reason(nested, seen) {
                return Some(reason);
            }
        }
        None
    }

    pub fn walk_component(&self, blob: &ComponentBlobPayload) -> Option<serde_json::Value> {
        ce2::walk_component(blob, &self.payload.class_defs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bsrefl::chunk_type;
    use crate::cdb::MaterialObjectPayload;

    const NO_ID: ResourceId = ResourceId {
        dir: 0,
        file: 0,
        ext: 0,
    };

    fn idx(name: &str) -> u32 {
        STRING_TABLE.iter().position(|s| *s == name).unwrap() as u32
    }

    fn chunk(kind: u32, body: &[u8]) -> Vec<u8> {
        let mut v = kind.to_le_bytes().to_vec();
        v.extend((body.len() as u32).to_le_bytes());
        v.extend(body);
        v
    }

    fn strt_offsets(strings: &[&str]) -> Vec<u32> {
        let mut at = 0u32;
        strings
            .iter()
            .map(|s| {
                let o = at;
                at += s.len() as u32 + 1;
                o
            })
            .collect()
    }

    fn stream(chunks_remaining: u32, strings: &[&str], extra: &[Vec<u8>]) -> Vec<u8> {
        let mut blob = Vec::new();
        for s in strings {
            blob.extend(s.as_bytes());
            blob.push(0);
        }
        let mut out = 0x0000_0008_4854_4542u64.to_le_bytes().to_vec();
        out.extend(4u32.to_le_bytes());
        out.extend(chunks_remaining.to_le_bytes());
        out.extend(chunk_type::STRT.to_le_bytes());
        out.extend((blob.len() as u32).to_le_bytes());
        out.extend(&blob);
        for c in extra {
            out.extend(c);
        }
        out
    }

    fn class(name: &str, fields: &[(&str, &str)]) -> ClassDefPayload {
        ClassDefPayload {
            class_name: name.to_owned(),
            class_name_index: idx(name),
            class_version: 1,
            class_flags: 0,
            field_count: fields.len() as u16,
            fields: fields
                .iter()
                .map(|(n, t)| FieldDefPayload {
                    name_index: idx(n),
                    type_index: idx(t),
                    data_offset: 0,
                    data_size: 0,
                })
                .collect(),
        }
    }

    fn blob(class: &str, body: Vec<u8>) -> ComponentBlobPayload {
        ComponentBlobPayload {
            class_name: class.to_owned(),
            is_diff: false,
            key: 0,
            body,
        }
    }

    fn str_body(s: &[u8]) -> Vec<u8> {
        let mut v = (s.len() as u16).to_le_bytes().to_vec();
        v.extend(s);
        v
    }

    fn obj(
        id: u32,
        rid: ResourceId,
        parent: Option<u32>,
        components: Vec<ComponentBlobPayload>,
    ) -> MaterialObjectPayload {
        MaterialObjectPayload {
            persistent_id: rid,
            db_id: id,
            base_object_db_id: 0,
            has_data: true,
            parent_db_id: parent,
            parent_resource: None,
            components,
        }
    }

    fn raw_crc32(data: &[u8]) -> u32 {
        let mut crc = 0u32;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        crc
    }

    #[test]
    fn crc32_is_raw_without_inversion() {
        assert_eq!(cdb::bethesda_crc32(b""), 0);
        for s in [&b"gun"[..], b"materials\\test\\wood", b"a", b"abc"] {
            assert_eq!(cdb::bethesda_crc32(s), raw_crc32(s));
        }
    }

    #[test]
    fn resource_id_normalizes_case_and_slashes() {
        let a = cdb::resource_id_from_path("Materials/Weapons/gun.mat");
        let b = cdb::resource_id_from_path("materials\\weapons\\gun.mat");
        let c = cdb::resource_id_from_path("MATERIALS\\WEAPONS\\GUN.MAT");
        assert_eq!(a, b);
        assert_eq!(b, c);
        assert_ne!(a, cdb::resource_id_from_path("materials/armor/gun.mat"));
        assert_ne!(a, cdb::resource_id_from_path("materials/weapons/rifle.mat"));
    }

    #[test]
    fn object_info_list_creates_material_objects() {
        let name = "BSComponentDB2::DBFileIndex::ObjectInfo";
        let rid = cdb::resource_id_from_path("materials/test/gun.mat");
        let mut body = strt_offsets(&[name])[0].to_le_bytes().to_vec();
        body.extend(1u32.to_le_bytes());
        for v in [rid.file, rid.ext, rid.dir, 1, 0] {
            body.extend(v.to_le_bytes());
        }
        body.push(1);
        let data = stream(3, &[name], &[chunk(chunk_type::LIST, &body)]);
        let cdb = MaterialsCdb::from_bytes(&data).unwrap();
        let o = cdb.lookup_by_path("materials/test/gun.mat").unwrap();
        assert_eq!(o.persistent_id, rid);
        assert_eq!(o.db_id, 1);
    }

    #[test]
    fn walk_component_single_string_fields() {
        let cases: [(&str, &str, &[u8], &str); 2] = [
            ("BSComponentDB::CTName", "Name", b"TestMaterial\0", "TestMaterial"),
            (
                "BSMaterial::MRTextureFile",
                "FileName",
                b"Data\\Textures\\test_color.dds\0",
                "Data\\Textures\\test_color.dds",
            ),
        ];
        for (class_name, field, raw, expected) in cases {
            let cdb = MaterialsCdb::from_payload(CdbPayload {
                class_defs: vec![class(class_name, &[(field, "String")])],
                objects: vec![],
                component_info: vec![],
            });
            let v = cdb.walk_component(&blob(class_name, str_body(raw))).unwrap();
            assert_eq!(v[field], expected);
        }
        let cdb = MaterialsCdb::from_payload(CdbPayload {
            class_defs: vec![class("BSComponentDB::CTName", &[("Name", "String")])],
            objects: vec![],
            component_info: vec![],
        });
        let mut body = 0u16.to_le_bytes().to_vec();
        body.extend(str_body(b"DiffName\0"));
        let mut diff = blob("BSComponentDB::CTName", body);
        diff.is_diff = true;
        assert_eq!(cdb.walk_component(&diff).unwrap()["Name"], "DiffName");
    }

    fn id_class(name: &str) -> ClassDefPayload {
        let mut c = class(name, &[("ID", "String")]);
        c.fields[0].type_index = 153;
        c
    }

    fn reference(class: &str, id: u32) -> ComponentBlobPayload {
        blob(class, id.to_le_bytes().to_vec())
    }

    fn name_blob(name: &[u8]) -> ComponentBlobPayload {
        blob("BSComponentDB::CTName", str_body(name))
    }

    #[test]
    fn get_ce2_material_projects_layer_names_and_records_path() {
        let path = "materials/test/native_only.mat";
        let root = obj(
            1,
            cdb::resource_id_from_path(path),
            None,
            vec![name_blob(b"native_root\0"), reference("BSMaterial::LayerID", 2)],
        );
        let layer = obj(2, NO_ID, None, vec![name_blob(b"native_layer\0")]);
        let mut cdb = MaterialsCdb::from_payload(CdbPayload {
            class_defs: vec![
                id_class("BSMaterial::LayerID"),
                class("BSComponentDB::CTName", &[("Name", "String")]),
            ],
            objects: vec![root, layer],
            component_info: vec![],
        });
        assert!(cdb.list_materials().is_empty());
        let mat = cdb.get_ce2_material(path).unwrap().unwrap();
        assert_eq!(mat.layers[0].name, "native_layer");
        assert_eq!(cdb.list_materials(), vec!["native_root".to_owned()]);
        assert!(cdb.get_ce2_material("materials/none.mat").unwrap().is_none());
    }

    #[test]
    fn projects_textures_through_layer_material_and_texture_set_references() {
        let tex = |s: &[u8]| blob("BSMaterial::MRTextureFile", str_body(s));
        let mut normal = tex(b"textures\\test_normal.dds\0");
        normal.key = 1;
        let payload = CdbPayload {
            class_defs: vec![
                id_class("BSMaterial::LayerID"),
                id_class("BSMaterial::MaterialID"),
                id_class("BSMaterial::TextureSetID"),
                class("BSMaterial::MRTextureFile", &[("FileName", "String")]),
            ],
            objects: vec![
                obj(1, NO_ID, None, vec![reference("BSMaterial::LayerID", 2)]),
                obj(2, NO_ID, None, vec![reference("BSMaterial::MaterialID", 3)]),
                obj(3, NO_ID, None, vec![reference("BSMaterial::TextureSetID", 4)]),
                obj(4, NO_ID, None, vec![tex(b"textures\\test_color.dds\0"), normal]),
            ],
            component_info: vec![],
        };
        let projected = ce2::project(&payload, 1).unwrap();
        assert_eq!(projected.layers.len(), 1);
        let ts = &projected.layers[0].texture_set;
        assert_eq!(ts.diffuse, "textures\\test_color.dds");
        assert_eq!(ts.normal, "textures\\test_normal.dds");
    }

}
