//! Starfield's `materials/materialsbeta.cdb` served as loose JSON `.mat` files, so a run that reads the game's archives
//! in place sees the `.mat` tree a Creation Kit export would have written.
//!
//! Each file is self-contained: components are merged through the base-object chain, the root names no parent, and
//! `Summary` holds the resolved layers.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;

use serde_json::{Map, Value, json};

use crate::cdb::{CdbPayload, ClassDefPayload, MAT_EXT, ResourceId, parse_cdb, resource_id_from_path};
use crate::ce2::{
    ComponentResolver, Components, LOCAL_ID_MASK, ObjectIndex, ST_BSCOMPONENTDB2_ID, ST_LIST, ST_MAP, ST_UNKNOWN,
    default_texture_replacement,
};
use crate::error::{MaterialError, Result};
use crate::string_table::STRING_TABLE;

pub const CDB_KEY: &str = "materials/materialsbeta.cdb";

/// Where DLC and Creations keep their own CDB: `materials/creations/<name>/materialsbeta.cdb`.
pub const CREATIONS_DIR: &str = "materials/creations";

const OWNED_LINKS: &[&str] = &[
    "BSMaterial::LayerID",
    "BSMaterial::MaterialID",
    "BSMaterial::TextureSetID",
    "BSMaterial::UVStreamID",
    "BSMaterial::BlenderID",
];

const TEXTURE_SLOTS: &[(&str, u32)] = &[
    ("Albedo", 0),
    ("Normal", 1),
    ("Opacity", 2),
    ("Roughness", 3),
    ("Metalness", 4),
    ("AmbientOcclusion", 5),
    ("Emissive", 7),
];

/// One database out of the base game's and each DLC/Creation's, with the root object of every material file.
pub(crate) fn merge_cdbs(cdbs: Vec<CdbPayload>) -> Result<(CdbPayload, HashMap<ResourceId, u32>)> {
    let count = cdbs.len();
    let mut merged = CdbPayload { class_defs: Vec::new(), objects: Vec::new(), component_info: Vec::new() };
    let mut roots: HashMap<ResourceId, u32> = HashMap::new();
    for (n, cdb) in cdbs.into_iter().enumerate() {
        let space = u32::try_from(n).ok().filter(|n| *n < 1 << 9).map(|n| n << 23).ok_or_else(|| too_many(count))?;
        for def in cdb.class_defs {
            match merged.class_defs.iter().find(|known| known.class_name == def.class_name) {
                None => merged.class_defs.push(def),
                Some(known) if same_layout(known, &def) => {}
                Some(_) => {
                    return Err(MaterialError::invalid(format!("CDB {n} lays out {} differently", def.class_name)));
                }
            }
        }
        // An object an earlier CDB already holds is not loaded again; links to it go to the earlier one.
        let local: HashMap<u32, Option<u32>> =
            cdb.objects.iter().map(|o| (o.db_id, roots.get(&o.persistent_id).copied())).collect();
        // A material file's root is the persistent object whose id is the hash of its path.
        let own_roots: HashMap<ResourceId, u32> = cdb
            .objects
            .iter()
            .filter(|o| o.persistent_id.ext == MAT_EXT && o.parent_db_id.is_none() && o.has_data)
            .map(|o| (o.persistent_id, o.db_id | space))
            .collect();
        for mut object in cdb.objects {
            if roots.contains_key(&object.persistent_id) {
                continue;
            }
            if object.db_id & !LOCAL_ID_MASK != 0 {
                return Err(MaterialError::invalid(format!("CDB {n}: object id {:#x} out of range", object.db_id)));
            }
            object.db_id |= space;
            object.parent_db_id = object.parent_db_id.map(|id| id | space);
            object.base_object_db_id = if let Some(earlier) = local.get(&object.base_object_db_id) {
                earlier.unwrap_or(object.base_object_db_id | space)
            } else if object.has_data
                && let Some(parent) = object.parent_resource
            {
                roots.get(&parent).or_else(|| own_roots.get(&parent)).copied().unwrap_or(0)
            } else {
                0
            };
            merged.objects.push(object);
        }
        for (id, root) in own_roots {
            roots.entry(id).or_insert(root);
        }
    }
    Ok((merged, roots))
}

pub struct MatJsonSource {
    cdb: CdbPayload,
    index: ObjectIndex,
    roots: HashMap<ResourceId, u32>,
}

impl MatJsonSource {
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        Self::from_cdbs(&[data])
    }

    /// The base game's CDB first, then each DLC/Creation CDB. As in the game, a material already loaded
    /// wins, and an object whose base object is in an earlier CDB names that base by its `.mat` path.
    pub fn from_cdbs(cdbs: &[&[u8]]) -> Result<Self> {
        Self::from_payloads(cdbs.iter().map(|data| parse_cdb(data)).collect::<Result<Vec<_>>>()?)
    }

    fn from_payloads(cdbs: Vec<CdbPayload>) -> Result<Self> {
        let (cdb, roots) = merge_cdbs(cdbs)?;
        let index = ObjectIndex::new(&cdb);
        Ok(Self { cdb, index, roots })
    }

    pub fn material_count(&self) -> usize {
        self.roots.len()
    }

    fn root(&self, key: &str) -> Option<u32> {
        key.ends_with(".mat")
            .then(|| self.roots.get(&resource_id_from_path(key)).copied())
            .flatten()
    }

    /// The `.mat` JSON for `key` (`materials/a/b.mat`, any case), or `None` when the CDB has no such material.
    pub fn render(&self, key: &str) -> Option<Value> {
        let root = self.root(key)?;
        let mut resolver = ComponentResolver::new(&self.cdb, &self.index);
        let class_defs: HashMap<&str, &ClassDefPayload> =
            self.cdb.class_defs.iter().map(|def| (def.class_name.as_str(), def)).collect();
        let writer = Writer { source: self, class_defs };

        let root_components = resolver.components(root)?;
        let mut objects = vec![writer.object(&root_components, None)];
        // Naming the shader model as parent keeps readers that classify a material by it (previs) working;
        // everything it would pass on is already resolved into this file.
        if let Some(parent) = self.shader_model_path(&root_components).filter(|path| !path.eq_ignore_ascii_case(key)) {
            objects[0]["Parent"] = Value::String(format!("Data\\{}", parent.replace('/', "\\")));
        }
        let mut queue: VecDeque<u32> = links(&root_components).collect();
        let mut owned = BTreeMap::new();
        while let Some(id) = queue.pop_front() {
            if id == root || owned.contains_key(&id) {
                continue;
            }
            let Some(components) = resolver.components(id) else { continue };
            queue.extend(links(&components));
            owned.insert(id, components);
        }
        let mut owned: Vec<_> = owned.into_iter().collect();
        owned.sort_by_key(|(id, _)| self.res_id(*id));
        objects.extend(owned.iter().map(|(id, components)| writer.object(components, Some(*id))));

        Some(json!({
            "Objects": objects,
            "Summary": summary(&root_components, &mut resolver),
            "Version": 1,
        }))
    }

    fn shader_model_path(&self, root: &Components) -> Option<String> {
        let name = data(root, "BSMaterial::ShaderModelComponent", 0)?.get("FileName")?.as_str()?;
        let path = format!("materials/layered/shadermodels/{name}.mat");
        self.root(&path).is_some().then_some(path)
    }

    fn res_id(&self, db_id: u32) -> Option<String> {
        let object = &self.cdb.objects[*self.index.0.get(&db_id)?];
        let id = object.persistent_id;
        Some(format!("res:{:08X}:{:08X}:{:08X}", id.dir, id.file, id.ext))
    }
}

fn same_layout(a: &ClassDefPayload, b: &ClassDefPayload) -> bool {
    a.class_version == b.class_version
        && a.class_flags == b.class_flags
        && a.fields.len() == b.fields.len()
        && a.fields.iter().zip(&b.fields).all(|(x, y)| x.name_index == y.name_index && x.type_index == y.type_index)
}

fn too_many(count: usize) -> MaterialError {
    MaterialError::invalid(format!("{count} CDBs: at most 512 can be merged"))
}

impl source_vfs::Source for MatJsonSource {
    fn read(&self, key: &str) -> io::Result<Vec<u8>> {
        let value = self.render(key).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        serde_json::to_vec_pretty(&value).map_err(io::Error::other)
    }

    fn has_file(&self, key: &str) -> bool {
        self.root(key).is_some()
    }

    // shortcut: the CDB stores only path hashes, so every folder under materials/ answers as present and
    // nothing can be listed; a request by name is the only way in. Upgrade if a caller must enumerate .mat files.
    fn has_dir(&self, key: &str) -> bool {
        key == "materials" || key.starts_with("materials/")
    }

    fn keys_under(&self, _prefix: &str) -> Vec<&str> {
        Vec::new()
    }
}

fn links(components: &Components) -> impl Iterator<Item = u32> + '_ {
    components.iter().filter_map(|((class, _), data)| {
        OWNED_LINKS.contains(&class.as_str()).then(|| id_field(data)).flatten()
    })
}

fn id_field(data: &Map<String, Value>) -> Option<u32> {
    data.get("ID")?.as_u64().and_then(|id| u32::try_from(id).ok()).filter(|id| *id != 0)
}

struct Writer<'a> {
    source: &'a MatJsonSource,
    class_defs: HashMap<&'a str, &'a ClassDefPayload>,
}

impl Writer<'_> {
    fn object(&self, components: &Components, id: Option<u32>) -> Value {
        let components: Vec<Value> = components
            .iter()
            .map(|((class, index), data)| {
                let mut component = self.typed_struct(class, data);
                component.insert("Index".into(), json!(index));
                Value::Object(component)
            })
            .collect();
        let mut object = Map::new();
        object.insert("Components".into(), Value::Array(components));
        if let Some(id) = id.and_then(|id| self.source.res_id(id)) {
            object.insert("ID".into(), Value::String(id));
        }
        object.insert("Parent".into(), Value::String(String::new()));
        Value::Object(object)
    }

    /// `{"Data": {...}, "Type": class, "Version": n}` as the Creation Kit writes a reflected struct.
    fn typed_struct(&self, class: &str, data: &Map<String, Value>) -> Map<String, Value> {
        let def = self.class_defs.get(class).copied();
        let mut fields = Map::new();
        for (name, value) in data {
            let field_type = def.and_then(|def| {
                def.fields.iter().find(|field| string(field.name_index) == name).map(|field| field.type_index)
            });
            if let Some(value) = self.typed(value, field_type) {
                fields.insert(name.clone(), value);
            }
        }
        let mut out = Map::new();
        out.insert("Data".into(), Value::Object(fields));
        out.insert("Type".into(), Value::String(class.to_owned()));
        if let Some(version) = def.map(|def| def.class_version).filter(|v| *v != 0) {
            out.insert("Version".into(), json!(version));
        }
        out
    }

    fn typed(&self, value: &Value, field_type: Option<u32>) -> Option<Value> {
        match (field_type, value) {
            // The walker does not read list and map chunks; an empty stand-in is no data.
            (Some(ST_LIST | ST_MAP), _) | (_, Value::Null) => None,
            (Some(ST_BSCOMPONENTDB2_ID), Value::Number(id)) => {
                let id = id.as_u64().and_then(|id| u32::try_from(id).ok())?;
                Some(Value::String(if id == 0 { String::new() } else { self.source.res_id(id)? }))
            }
            (Some(ty), Value::Object(data)) if ty > ST_UNKNOWN => Some(Value::Object(self.typed_struct(string(ty), data))),
            _ => Some(value.clone()),
        }
    }
}

fn string(index: u32) -> &'static str {
    STRING_TABLE.get(index as usize).copied().unwrap_or(STRING_TABLE[18])
}

fn data<'a>(components: &'a Components, class: &str, index: u32) -> Option<&'a Map<String, Value>> {
    components.get(&(class.to_owned(), index))
}

fn linked(resolver: &mut ComponentResolver<'_>, components: &Components, class: &str, index: u32) -> Components {
    data(components, class, index).and_then(id_field).and_then(|id| resolver.components(id)).unwrap_or_default()
}

fn value<'a>(components: &'a Components, class: &str, index: u32) -> Option<&'a Value> {
    data(components, class, index)?.get("Value")
}

fn float(components: &Components, class: &str, index: u32, default: f64) -> f64 {
    value(components, class, index).and_then(Value::as_f64).unwrap_or(default)
}

fn boolean(components: &Components, class: &str, index: u32, default: bool) -> bool {
    value(components, class, index).and_then(Value::as_bool).unwrap_or(default)
}

fn text<'a>(components: &'a Components, class: &str, default: &'a str) -> &'a str {
    value(components, class, 0).and_then(Value::as_str).unwrap_or(default)
}

fn vector(value: Option<&Value>, default: [f64; 4]) -> Value {
    let get = |name: &str, default: f64| value.and_then(|v| v.get(name)).and_then(Value::as_f64).unwrap_or(default);
    json!({ "x": get("x", default[0]), "y": get("y", default[1]), "z": get("z", default[2]), "w": get("w", default[3]) })
}

/// A texture slot as `Summary` lists it, or `None` when the slot names no file and no replacement.
fn texture(set: &Components, slot: u32, default: [f64; 4]) -> Option<Value> {
    let file = data(set, "BSMaterial::MRTextureFile", slot).and_then(|d| d.get("FileName")).and_then(Value::as_str).unwrap_or("");
    let replacement = data(set, "BSMaterial::TextureReplacement", slot);
    let enabled = replacement.and_then(|d| d.get("Enabled")).and_then(Value::as_bool).unwrap_or(false);
    if file.is_empty() && !enabled {
        return None;
    }
    let color = replacement.and_then(|d| d.get("Color")).and_then(|c| c.get("Value"));
    Some(json!({ "File": file, "Replacement": vector(color, default), "UseReplacement": enabled }))
}

fn uv_stream(stream: &Components) -> Value {
    // The enum counts UV sets from one: "Two" is the mesh's second set, Summary channel 1.
    let channel = match text(stream, "BSMaterial::Channel", "One") {
        "Two" => 1,
        "Three" => 2,
        "Four" => 3,
        _ => 0,
    };
    let pair = |class: &str, default: f64| {
        let value = value(stream, class, 0);
        let get = |name: &str| value.and_then(|v| v.get(name)).and_then(Value::as_f64).unwrap_or(default);
        json!({ "x": get("x"), "y": get("y") })
    };
    json!({ "Channel": channel, "Offset": pair("BSMaterial::Offset", 0.0), "Scale": pair("BSMaterial::Scale", 1.0) })
}

fn replacement_default(slot: u32) -> [f64; 4] {
    default_texture_replacement(slot).unwrap_or([1.0; 4]).map(f64::from)
}

fn summary(root: &Components, resolver: &mut ComponentResolver<'_>) -> Value {
    let mut layers = Map::new();
    for index in 0..6 {
        let Some(layer_id) = data(root, "BSMaterial::LayerID", index).and_then(id_field) else { continue };
        let Some(layer) = resolver.components(layer_id) else { continue };
        let material = linked(resolver, &layer, "BSMaterial::MaterialID", 0);
        let set = linked(resolver, &material, "BSMaterial::TextureSetID", 0);
        let stream = linked(resolver, &layer, "BSMaterial::UVStreamID", 0);

        let mut textures = Map::new();
        for (name, slot) in TEXTURE_SLOTS {
            if let Some(texture) = texture(&set, *slot, replacement_default(*slot)) {
                textures.insert((*name).into(), texture);
            }
        }
        let mut summary = Map::new();
        summary.insert("Parent".into(), Value::String(String::new()));
        summary.insert("Textures".into(), Value::Object(textures));
        if let Some(color) = value(&material, "BSMaterial::Color", 0) {
            summary.insert("Tint".into(), vector(Some(color), [1.0, 1.0, 1.0, 0.0]));
        }
        summary.insert("UseVertexColorAsTint".into(), json!(boolean(&material, "BSMaterial::ParamBool", 0, false)));
        summary.insert("UVStream".into(), uv_stream(&stream));
        if index > 0 {
            let blender = linked(resolver, root, "BSMaterial::BlenderID", index - 1);
            if !blender.is_empty() {
                summary.insert("Blender".into(), blender_summary(&blender, resolver));
            }
        }
        layers.insert(format!("Layer{}", index + 1), Value::Object(summary));
    }
    Value::Object(layers)
}

fn blender_summary(blender: &Components, resolver: &mut ComponentResolver<'_>) -> Value {
    let flag = |index: u32, default: bool| json!(boolean(blender, "BSMaterial::ParamBool", index, default));
    let param = |index: u32, default: f64| json!(float(blender, "BSMaterial::MaterialParamFloat", index, default));
    let mask = texture(blender, 0, [1.0; 4]).unwrap_or_else(|| json!({ "File": "", "UseReplacement": false }));
    let stream = linked(resolver, blender, "BSMaterial::UVStreamID", 0);
    json!({
        "BlendMask": mask,
        "BlendMode": text(blender, "BSMaterial::BlendModeComponent", "Linear"),
        "BlendPosition": param(2, 0.5),
        "BlendContrast": param(3, 1.0),
        "MaskIntensity": param(4, 1.0),
        "BlendTextureAlbedo": flag(0, true),
        "BlendTextureMetal": flag(1, true),
        "BlendTextureRoughness": flag(2, true),
        "BlendTextureNormal": flag(3, true),
        "BlendTextureAdditiveNormal": flag(4, true),
        "VertexAlpha": flag(5, false),
        "BlendTextureAo": flag(6, true),
        "VertexColorChannel": text(blender, "BSMaterial::ColorChannelTypeComponent", "Red"),
        "UVStream": uv_stream(&stream),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(name: &str, field: &str, field_type: u32) -> ClassDefPayload {
        let index = |s: &str| STRING_TABLE.iter().position(|t| *t == s).unwrap() as u32;
        ClassDefPayload {
            class_name: name.to_owned(),
            class_name_index: index(name),
            class_version: 0,
            class_flags: 0,
            field_count: 1,
            fields: vec![crate::cdb::FieldDefPayload { name_index: index(field), type_index: field_type, data_offset: 0, data_size: 0 }],
        }
    }

    fn mat(file: u32) -> ResourceId {
        ResourceId { dir: 7, file, ext: MAT_EXT }
    }

    fn object(db_id: u32, persistent_id: Option<ResourceId>, base: u32, parent_resource: Option<ResourceId>, components: Vec<(&str, Vec<u8>)>) -> crate::cdb::MaterialObjectPayload {
        crate::cdb::MaterialObjectPayload {
            persistent_id: persistent_id.unwrap_or(ResourceId { dir: 0, file: 0, ext: 0 }),
            db_id,
            base_object_db_id: base,
            has_data: true,
            parent_db_id: if persistent_id.is_some() { None } else { Some(1) },
            parent_resource,
            components: components
                .into_iter()
                .map(|(class_name, body)| crate::cdb::ComponentBlobPayload { class_name: class_name.to_owned(), is_diff: false, key: 0, body })
                .collect(),
        }
    }

    fn name(text: &str) -> Vec<u8> {
        let mut body = (text.len() as u16).to_le_bytes().to_vec();
        body.extend(text.as_bytes());
        body
    }

    #[test]
    fn creation_cdbs_inherit_across_files_and_do_not_replace_loaded_materials() {
        let cdb = |objects| CdbPayload {
            class_defs: vec![class("BSMaterial::LayerID", "ID", ST_BSCOMPONENTDB2_ID), class("BSComponentDB::CTName", "Name", crate::ce2::ST_STRING)],
            objects,
            component_info: vec![],
        };
        let base = cdb(vec![
            object(1, Some(mat(1)), 0, None, vec![("BSMaterial::LayerID", 2u32.to_le_bytes().to_vec()), ("BSComponentDB::CTName", name("base"))]),
            object(2, None, 0, None, vec![("BSComponentDB::CTName", name("base layer"))]),
        ]);
        let creation = cdb(vec![
            object(1, Some(mat(1)), 0, None, vec![("BSComponentDB::CTName", name("copy"))]),
            object(3, Some(mat(3)), 1, None, vec![]),
            object(4, Some(mat(4)), 9, Some(mat(1)), vec![("BSMaterial::LayerID", 5u32.to_le_bytes().to_vec())]),
            object(5, None, 0, None, vec![("BSComponentDB::CTName", name("creation layer"))]),
        ]);
        let source = MatJsonSource::from_payloads(vec![base, creation]).unwrap();
        let mut resolver = ComponentResolver::new(&source.cdb, &source.index);
        let mut resolve = |file: u32| {
            let root = resolver.components(source.roots[&mat(file)]).unwrap();
            let name = data(&root, "BSComponentDB::CTName", 0).unwrap()["Name"].clone();
            let layer = linked(&mut resolver, &root, "BSMaterial::LayerID", 0);
            (name, data(&layer, "BSComponentDB::CTName", 0).unwrap()["Name"].clone())
        };
        assert_eq!(resolve(1), (json!("base"), json!("base layer")), "the base game's material is kept");
        assert_eq!(resolve(3), (json!("base"), json!("base layer")), "a base that is a copy of a loaded material is the loaded one");
        assert_eq!(resolve(4), (json!("base"), json!("creation layer")), "the parent .mat stands in for a base in another CDB");
    }

}
