use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;

use indexmap::IndexMap;

pub const FLOAT_NAN_TAG: u64 = 1u64 << 32;

#[derive(Debug, Clone, PartialEq)]
pub enum NifValue {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    FloatNan(u64),
    String(String),
    Ref(i32),
    Vec3([f32; 3]),
    Vec4([f32; 4]),
    Matrix33([[f32; 3]; 3]),
    Matrix44([[f32; 4]; 4]),
    Color3([f32; 3]),
    Color4([f32; 4]),
    Quaternion([f32; 4]),
    Array(Vec<NifValue>),
    Struct(IndexMap<String, NifValue>),
    Bytes(Vec<u8>),
    Char(String),
}

pub(crate) fn value_f64(value: Option<&NifValue>) -> Option<f64> {
    match value? {
        NifValue::Float(value) => Some(*value),
        NifValue::Int(value) => Some(*value as f64),
        NifValue::UInt(value) => Some(*value as f64),
        _ => None,
    }
}

impl NifValue {
    pub fn as_i64(&self) -> i64 {
        match self {
            NifValue::Int(i) => *i,
            NifValue::UInt(u) => *u as i64,
            NifValue::Bool(b) => {
                if *b {
                    1
                } else {
                    0
                }
            }
            NifValue::Ref(r) => *r as i64,
            NifValue::Float(f) => *f as i64,
            NifValue::FloatNan(_) => 0,
            _ => 0,
        }
    }
    pub fn as_usize(&self) -> usize {
        let v = self.as_i64();
        if v < 0 { 0 } else { v as usize }
    }
}

fn hash_nif_value(value: &NifValue, hasher: &mut DefaultHasher) {
    std::mem::discriminant(value).hash(hasher);
    match value {
        NifValue::Null => {}
        NifValue::Bool(value) => value.hash(hasher),
        NifValue::Int(value) => value.hash(hasher),
        NifValue::UInt(value) => value.hash(hasher),
        NifValue::Float(value) => value.to_bits().hash(hasher),
        NifValue::FloatNan(value) => value.hash(hasher),
        NifValue::String(value) => value.hash(hasher),
        NifValue::Ref(value) => value.hash(hasher),
        NifValue::Vec3(value) => {
            for item in value {
                item.to_bits().hash(hasher);
            }
        }
        NifValue::Vec4(value) | NifValue::Color4(value) | NifValue::Quaternion(value) => {
            for item in value {
                item.to_bits().hash(hasher);
            }
        }
        NifValue::Matrix33(value) => {
            for row in value {
                for item in row {
                    item.to_bits().hash(hasher);
                }
            }
        }
        NifValue::Matrix44(value) => {
            for row in value {
                for item in row {
                    item.to_bits().hash(hasher);
                }
            }
        }
        NifValue::Color3(value) => {
            for item in value {
                item.to_bits().hash(hasher);
            }
        }
        NifValue::Array(items) => {
            items.len().hash(hasher);
            for item in items {
                hash_nif_value(item, hasher);
            }
        }
        NifValue::Struct(fields) => {
            fields.len().hash(hasher);
            for (key, value) in fields {
                key.hash(hasher);
                hash_nif_value(value, hasher);
            }
        }
        NifValue::Bytes(value) => value.hash(hasher),
        NifValue::Char(value) => value.hash(hasher),
    }
}

#[derive(Debug, Clone, Default)]
pub struct NifHeader {
    pub header_string: String,
    pub version: (u8, u8, u8, u8),
    pub version_packed: u32,
    pub endian_type: u8,
    pub user_version: u32,
    pub bs_version: u32,
    pub num_blocks: u32,
    pub creator: String,
    pub export_info: Vec<String>,
    pub sf_export_data: Vec<u8>,
    pub block_type_names: Vec<String>,
    pub block_type_index: Vec<u16>,
    pub block_sizes: Vec<u32>,
    pub strings: Vec<String>,
    pub max_string_length: u32,
    pub num_groups: u32,
    pub groups: Vec<u32>,
    pub footer_roots: Vec<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawVertexLayout {
    /// `BSVertexDataSSE` elements rather than `BSVertexData`.
    pub sse: bool,
    /// The vertex attribute flags (`Vertex Desc >> 44`) the bytes were read with.
    pub attributes: u64,
}

impl RawVertexLayout {
    pub fn stride(self) -> usize {
        crate::io::reader::bs_vertex_data_size(self.element_type(), self.attributes)
    }

    pub(crate) fn element_type(self) -> &'static str {
        if self.sse { "BSVertexDataSSE" } else { "BSVertexData" }
    }
}

pub struct RawGeometry {
    layout: RawVertexLayout,
    vertex_data: Option<Vec<u8>>,
    triangles: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct NifBlock {
    pub block_id: usize,
    pub type_name: String,
    pub fields: IndexMap<String, NifValue>,
    pub remainder: Vec<u8>,
    pub original_bytes: Option<Vec<u8>>,
    pub original_content_hash: Option<u64>,
    /// Set when the reader left this shape's "Vertex Data" and "Triangles" as file bytes (`NifValue::Bytes`) instead of a value
    /// tree per vertex (about 90 times the bytes). Once those fields are arrays it means nothing.
    pub raw_vertex_layout: Option<RawVertexLayout>,
}

impl NifBlock {
    pub fn new(block_id: usize, type_name: impl Into<String>) -> Self {
        Self {
            block_id,
            type_name: type_name.into(),
            fields: IndexMap::new(),
            remainder: Vec::new(),
            original_bytes: None,
            original_content_hash: None,
            raw_vertex_layout: None,
        }
    }

    pub fn raw_vertex_data(&self) -> Option<(&[u8], RawVertexLayout)> {
        match (self.get_field("Vertex Data"), self.raw_vertex_layout) {
            (Some(NifValue::Bytes(raw)), Some(layout)) => Some((raw, layout)),
            _ => None,
        }
    }

    /// The serialized "Triangles" (three little-endian `u16` each), when the reader left them as bytes.
    pub fn raw_triangles(&self) -> Option<&[u8]> {
        match (self.get_field("Triangles"), self.raw_vertex_layout) {
            (Some(NifValue::Bytes(raw)), Some(_)) => Some(raw),
            _ => None,
        }
    }

    /// The shape's vertices as decoded values, whichever way "Vertex Data" is held. Serialized vertices are decoded for this call only.
    pub fn vertex_data(&self) -> std::borrow::Cow<'_, [NifValue]> {
        match (self.raw_vertex_data(), self.get_field("Vertex Data")) {
            (Some((raw, layout)), _) => crate::io::reader::decode_raw_vertex_data(raw, layout).into(),
            (None, Some(NifValue::Array(vertices))) => vertices.as_slice().into(),
            _ => Vec::new().into(),
        }
    }

    /// Decodes a NiTransformData block the retarget loader left whole (all in `remainder`, no fields) into the fields a full
    /// read gives. `false` when the block is not one.
    pub fn inflate_transform_data(&mut self) -> bool {
        if self.type_name != "NiTransformData" || !self.fields.is_empty() || self.remainder.is_empty() {
            return false;
        }
        let raw = std::mem::take(&mut self.remainder);
        if crate::io::reader::decode_transform_data(self, &raw).is_err() {
            self.fields.clear();
            self.remainder = raw;
            return false;
        }
        true
    }

    /// Decodes serialized geometry in place to the arrays a full read gives. Returns what it replaced (for
    /// [`Self::restore_raw_geometry`]), or `None` when nothing was serialized.
    pub fn inflate_geometry(&mut self) -> Option<RawGeometry> {
        let layout = self.raw_vertex_layout?;
        let mut swap = |name: &str, decode: &dyn Fn(&[u8]) -> Vec<NifValue>| match self.get_field_mut(name) {
            Some(value @ NifValue::Bytes(_)) => {
                let NifValue::Bytes(raw) = std::mem::replace(value, NifValue::Null) else { unreachable!() };
                *value = NifValue::Array(decode(&raw));
                Some(raw)
            }
            _ => None,
        };
        let vertex_data = swap("Vertex Data", &|raw| crate::io::reader::decode_raw_vertex_data(raw, layout));
        let triangles = swap("Triangles", &crate::io::reader::decode_raw_triangles);
        self.raw_vertex_layout = None;
        (vertex_data.is_some() || triangles.is_some()).then_some(RawGeometry { layout, vertex_data, triangles })
    }

    pub fn restore_raw_geometry(&mut self, raw: RawGeometry) {
        for (name, bytes) in [("Vertex Data", raw.vertex_data), ("Triangles", raw.triangles)] {
            if let Some(bytes) = bytes {
                self.set_field(name, NifValue::Bytes(bytes));
            }
        }
        self.raw_vertex_layout = Some(raw.layout);
    }

    /// Exact match first, then the bare name of disambiguated keys (`"name:suffix"` → `"name"`).
    pub fn get_field(&self, name: &str) -> Option<&NifValue> {
        if let Some(v) = self.fields.get(name) {
            return Some(v);
        }
        for (key, val) in self.fields.iter() {
            let bare = bare_name(key);
            if bare == name {
                return Some(val);
            }
        }
        None
    }

    pub fn get_field_mut(&mut self, name: &str) -> Option<&mut NifValue> {
        if self.fields.contains_key(name) {
            return self.fields.get_mut(name);
        }
        let matching_key = self
            .fields
            .keys()
            .find(|key| bare_name(key) == name)
            .cloned()?;
        self.fields.get_mut(&matching_key)
    }

    /// Exact match first, then bare name; appends a new entry when no slot matches.
    pub fn set_field(&mut self, name: &str, value: NifValue) {
        if self.fields.contains_key(name) {
            self.fields.insert(name.to_string(), value);
            return;
        }
        let matching_key: Option<String> =
            self.fields.keys().find(|k| bare_name(k) == name).cloned();
        if let Some(key) = matching_key {
            self.fields.insert(key, value);
            return;
        }
        self.fields.insert(name.to_string(), value);
    }

    /// Includes refs inside `Struct` values (compound types like `NiControllerSequence` controlled blocks) and arrays of structs.
    pub fn get_refs(&self, schema: &crate::schema::NifSchema) -> Vec<i32> {
        let mut out: Vec<i32> = Vec::new();
        for (name, value) in self.fields.iter() {
            if let Some(fdef) = schema.get_field_def_by_key(&self.type_name, name) {
                collect_refs_from_value(value, fdef, schema, &mut out);
            }
        }
        out
    }

    /// `[(field_name, [block_ids])]` for each Ref/Ptr field with at least one valid ref, in insertion order.
    pub fn get_all_ref_fields(&self, schema: &crate::schema::NifSchema) -> Vec<(String, Vec<i32>)> {
        let mut out: Vec<(String, Vec<i32>)> = Vec::new();
        for (name, value) in self.fields.iter() {
            let Some(fdef) = schema.get_field_def_by_key(&self.type_name, name) else {
                continue;
            };
            if !is_ref_field(fdef) {
                continue;
            }
            let mut refs: Vec<i32> = Vec::new();
            collect_ref_scalars(value, &mut refs);
            if !refs.is_empty() {
                out.push((name.clone(), refs));
            }
        }
        out
    }

    pub fn content_hash(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.type_name.hash(&mut hasher);
        for (key, value) in self.fields.iter() {
            key.hash(&mut hasher);
            hash_nif_value(value, &mut hasher);
        }
        self.remainder.hash(&mut hasher);
        hasher.finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawBlockContext {
    version_packed: u32,
    endian_type: u8,
    user_version: u32,
    bs_version: u32,
    strings: Vec<String>,
}

impl RawBlockContext {
    pub fn from_header(header: &NifHeader) -> Self {
        Self {
            version_packed: header.version_packed,
            endian_type: header.endian_type,
            user_version: header.user_version,
            bs_version: header.bs_version,
            strings: header.strings.clone(),
        }
    }

    pub fn matches_header(&self, header: &NifHeader) -> bool {
        self.version_packed == header.version_packed
            && self.endian_type == header.endian_type
            && self.user_version == header.user_version
            && self.bs_version == header.bs_version
            && self.strings == header.strings
    }
}

#[derive(Debug, Clone, Default)]
pub struct NifFile {
    pub header: NifHeader,
    pub blocks: Vec<NifBlock>,
    pub path: Option<PathBuf>,
    pub raw_block_context: Option<RawBlockContext>,
}

#[cfg(test)]
thread_local! {
    /// Tests set this to decode every vertex and animation key at load, the reference the serialized path must match.
    pub(crate) static DECODE_GEOMETRY_AT_LOAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl NifFile {
    pub fn inflate_geometry(&mut self) {
        for block in &mut self.blocks {
            block.inflate_geometry();
        }
    }

    pub fn from_bytes(bytes: &[u8], path: Option<PathBuf>) -> Result<Self, crate::io::ReadError> {
        let schema = &*crate::schema::SCHEMA;
        let mut nif = crate::io::NifReader::read(bytes, schema)?;
        nif.path = path;
        Ok(nif)
    }

    /// Parses a complete NIF without the writer-only original block bytes and hashes.
    pub fn from_bytes_lean(
        bytes: &[u8],
        path: Option<PathBuf>,
    ) -> Result<Self, crate::io::ReadError> {
        let schema = &*crate::schema::SCHEMA;
        let mut nif = crate::io::NifReader::read_lean(bytes, schema)?;
        nif.path = path;
        Ok(nif)
    }

    /// Parses a NIF keeping each BSTriShape's "Vertex Data" and "Triangles" (and each NiTransformData) as serialized bytes
    /// ([`NifBlock::raw_vertex_layout`]) instead of value trees 50-90 times larger; [`Self::inflate_geometry`] decodes it for
    /// code that reads those fields.
    pub fn from_bytes_serialized_geometry(bytes: &[u8], path: Option<PathBuf>) -> Result<Self, crate::io::ReadError> {
        let schema = &*crate::schema::SCHEMA;
        let mut nif = crate::io::NifReader::read_with_options(bytes, schema, crate::io::reader::NifReadOptions::serialized_bulk_data())?;
        nif.path = path;
        Ok(nif)
    }

    /// Parses a NIF for inspection, keeping bulk payloads (`Vertex Data`, `Triangles`, `ByteArray` data such as a
    /// `bhkPhysicsSystem` packfile) as serialized bytes (`NifValue::Bytes`). The writer rejects the raw geometry arrays, so edit
    /// a NIF loaded with [`Self::from_bytes`].
    pub fn from_bytes_raw_arrays(
        bytes: &[u8],
        path: Option<PathBuf>,
    ) -> Result<Self, crate::io::ReadError> {
        let schema = &*crate::schema::SCHEMA;
        let mut nif = crate::io::NifReader::read_with_options(
            bytes,
            schema,
            crate::io::reader::NifReadOptions::raw_arrays_lean(),
        )?;
        nif.path = path;
        Ok(nif)
    }

    pub fn load(path: impl Into<PathBuf>) -> Result<Self, crate::io::ReadError> {
        let path: PathBuf = path.into();
        let bytes = source_vfs::read(&path).map_err(|e| {
            crate::io::ReadError::Other(format!("failed to read {}: {}", path.display(), e))
        })?;
        Self::from_bytes(&bytes, Some(path))
    }

    pub fn load_lean(path: impl Into<PathBuf>) -> Result<Self, crate::io::ReadError> {
        let path: PathBuf = path.into();
        let bytes = source_vfs::read(&path).map_err(|e| {
            crate::io::ReadError::Other(format!("failed to read {}: {}", path.display(), e))
        })?;
        Self::from_bytes_lean(&bytes, Some(path))
    }

    pub fn load_raw_arrays(path: impl Into<PathBuf>) -> Result<Self, crate::io::ReadError> {
        let path: PathBuf = path.into();
        let bytes = source_vfs::read(&path).map_err(|e| {
            crate::io::ReadError::Other(format!("failed to read {}: {}", path.display(), e))
        })?;
        Self::from_bytes_raw_arrays(&bytes, Some(path))
    }

    pub(crate) fn load_for_header_retarget(
        path: impl Into<PathBuf>,
        target_game: &str,
    ) -> Result<Self, crate::io::ReadError> {
        let path: PathBuf = path.into();
        let bytes = source_vfs::read(&path).map_err(|e| {
            crate::io::ReadError::Other(format!("failed to read {}: {}", path.display(), e))
        })?;
        Self::from_bytes_for_header_retarget(&bytes, path, target_game)
    }

    pub(crate) fn from_bytes_for_header_retarget(
        bytes: &[u8], path: PathBuf, target_game: &str,
    ) -> Result<Self, crate::io::ReadError> {
        let mut header_reader = crate::io::BasicReader::new(std::io::Cursor::new(bytes));
        let source_header = crate::io::reader::read_header(&mut header_reader)?;
        let target_header = Self::new(target_game).header;
        let will_retarget = source_header.version_packed != target_header.version_packed
            || source_header.user_version != target_header.user_version
            || source_header.bs_version != target_header.bs_version;
        if will_retarget {
            let schema = &*crate::schema::SCHEMA;
            #[cfg(test)]
            let options = if DECODE_GEOMETRY_AT_LOAD.get() {
                crate::io::reader::NifReadOptions::compact_lean()
            } else {
                crate::io::reader::NifReadOptions::serialized_bulk_data()
            };
            #[cfg(not(test))]
            let options = crate::io::reader::NifReadOptions::serialized_bulk_data();
            let mut nif = crate::io::NifReader::read_with_options(bytes, schema, options)?;
            nif.path = Some(path);
            Ok(nif)
        } else {
            Self::from_bytes(bytes, Some(path))
        }
    }

    /// Bytes of the NIF at `path` that [`Self::load_for_header_retarget`] leaves serialized (its BSTriShape and NiTransformData
    /// blocks, by the header's block sizes); 0 when the header does not read.
    pub fn serialized_block_bytes(path: &std::path::Path) -> u64 {
        let Ok(file) = source_vfs::open(path) else { return 0 };
        let mut reader = crate::io::BasicReader::new(std::io::BufReader::new(file));
        let Ok(header) = crate::io::reader::read_header(&mut reader) else { return 0 };
        if reader.big_endian {
            return 0;
        }
        let schema = &*crate::schema::SCHEMA;
        header
            .block_type_index
            .iter()
            .zip(&header.block_sizes)
            .filter(|(index, _)| {
                header
                    .block_type_names
                    .get(**index as usize)
                    .is_some_and(|name| name == "NiTransformData" || schema.is_subtype_of(name, "BSTriShape"))
            })
            .map(|(_, size)| u64::from(*size))
            .sum()
    }

    /// Reads external material and texture references without decoding unrelated sized blocks. Legacy NIFs use the full
    /// reader.
    pub fn load_referenced_asset_paths(
        path: impl Into<PathBuf>,
    ) -> Result<ReferencedAssetPaths, crate::io::ReadError> {
        let path = path.into();
        let file = source_vfs::open(&path).map_err(|e| {
            crate::io::ReadError::Other(format!("failed to read {}: {}", path.display(), e))
        })?;
        let schema = &*crate::schema::SCHEMA;
        match crate::io::NifReader::read_referenced_asset_paths(file, schema)? {
            Some(refs) => Ok(refs),
            None => Self::load(path).map(|nif| nif.referenced_asset_paths()),
        }
    }

    pub fn to_bytes(&mut self) -> Result<Vec<u8>, crate::io::WriteError> {
        let schema = &*crate::schema::SCHEMA;
        crate::io::NifWriter::write_to_bytes(self, schema)
    }

    /// `None` saves to the path the NIF was loaded from.
    pub fn save(&mut self, path: Option<PathBuf>) -> Result<(), crate::io::WriteError> {
        let target = path
            .or_else(|| self.path.clone())
            .ok_or_else(|| crate::io::WriteError::Other("no filepath specified".to_string()))?;
        self.normalize_texture_paths();
        let bytes = self.to_bytes()?;
        std::fs::write(&target, &bytes).map_err(|e| {
            crate::io::WriteError::Other(format!("failed to write {}: {}", target.display(), e))
        })?;
        self.path = Some(target);
        Ok(())
    }

    /// Accepts the aliases `"fo4"`, `"skyrimse"`, `"fo76"` and `"starfield"`; unknown values get FO4 defaults.
    pub fn new(game: &str) -> Self {
        let mut nif = NifFile::default();
        let (version, user_version, bs_version) = default_game_versions(game);
        nif.header.header_string = format!(
            "Gamebryo File Format, Version {}.{}.{}.{}",
            version.0, version.1, version.2, version.3
        );
        nif.header.version = version;
        nif.header.version_packed = ((version.0 as u32) << 24)
            | ((version.1 as u32) << 16)
            | ((version.2 as u32) << 8)
            | (version.3 as u32);
        nif.header.user_version = user_version;
        nif.header.bs_version = bs_version;
        nif.header.endian_type = 1;
        nif.header.export_info = vec![String::new(), String::new(), String::new()];

        let root_type = if matches!(
            game.to_ascii_lowercase().as_str(),
            "morrowind" | "tes3" | "oblivion" | "tes4"
        ) {
            "NiNode"
        } else {
            "BSFadeNode"
        };
        let mut root = NifBlock::new(0, root_type);
        root.set_field("Name", NifValue::String(String::new()));
        root.set_field("Num Extra Data List", NifValue::UInt(0));
        root.set_field("Extra Data List", NifValue::Array(Vec::new()));
        root.set_field("Controller", NifValue::Ref(-1));
        root.set_field("Flags", NifValue::UInt(14));
        root.set_field("Translation", NifValue::Vec3([0.0, 0.0, 0.0]));
        root.set_field(
            "Rotation",
            NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]),
        );
        root.set_field("Scale", NifValue::Float(1.0));
        root.set_field("Collision Object", NifValue::Ref(-1));
        root.set_field("Num Children", NifValue::UInt(0));
        root.set_field("Children", NifValue::Array(Vec::new()));
        nif.blocks.push(root);
        nif.header.num_blocks = 1;
        nif.header.block_type_names = vec![root_type.to_string()];
        nif.header.block_type_index = vec![0];
        nif.header.block_sizes = vec![0];
        nif.header.footer_roots = vec![0];
        nif
    }

    pub fn add_block(
        &mut self,
        type_name: impl Into<String>,
        fields: Option<IndexMap<String, NifValue>>,
    ) -> usize {
        let type_name: String = type_name.into();
        let bid = self.blocks.len();
        let mut block = NifBlock::new(bid, type_name.clone());
        for fdef in crate::schema::SCHEMA.get_all_fields(&type_name) {
            if fdef.is_abstract {
                continue;
            }
            let key = field_key(fdef);
            block
                .fields
                .insert(key, default_value_for_field(fdef, &crate::schema::SCHEMA));
        }
        if let Some(initial) = fields {
            for (k, v) in initial {
                block.fields.insert(k, v);
            }
        }
        self.blocks.push(block);

        if !self.header.block_type_names.iter().any(|n| n == &type_name) {
            self.header.block_type_names.push(type_name.clone());
        }
        let type_idx = self
            .header
            .block_type_names
            .iter()
            .position(|n| n == &type_name)
            .unwrap_or(0) as u16;
        self.header.block_type_index.push(type_idx);
        self.header.block_sizes.push(0);
        self.header.num_blocks = self.blocks.len() as u32;
        bid
    }

    pub fn insert_block(&mut self, index: usize, type_name: impl Into<String>) -> usize {
        let index = index.min(self.blocks.len());
        let block_id = self.add_block(type_name, None);
        let block = self.blocks.pop().unwrap();
        let type_index = self.header.block_type_index.pop().unwrap();
        let block_size = self.header.block_sizes.pop().unwrap();
        for existing in &mut self.blocks {
            for value in existing.fields.values_mut() {
                shift_refs_at_or_after(value, index);
            }
        }
        for root in &mut self.header.footer_roots {
            if *root >= index as i32 {
                *root += 1;
            }
        }
        self.blocks.insert(index, block);
        self.header.block_type_index.insert(index, type_index);
        self.header.block_sizes.insert(index, block_size);
        for (new_id, block) in self.blocks.iter_mut().enumerate() {
            block.block_id = new_id;
        }
        self.header.num_blocks = self.blocks.len() as u32;
        debug_assert_eq!(block_id, self.blocks.len() - 1);
        index
    }

    /// Removes blocks by id and remaps every remaining Ref/Ptr to the new index space. Refs to removed blocks become `-1`.
    pub fn remove_blocks(&mut self, block_ids: &[usize]) {
        if block_ids.is_empty() {
            return;
        }
        let remove: HashSet<usize> = block_ids.iter().copied().collect();

        let mut id_map: HashMap<i32, i32> = HashMap::with_capacity(self.blocks.len());
        let mut new_id: i32 = 0;
        for old_id in 0..self.blocks.len() {
            if remove.contains(&old_id) {
                id_map.insert(old_id as i32, -1);
            } else {
                id_map.insert(old_id as i32, new_id);
                new_id += 1;
            }
        }

        let mut new_blocks: Vec<NifBlock> = Vec::with_capacity(self.blocks.len() - remove.len());
        for mut block in std::mem::take(&mut self.blocks) {
            if remove.contains(&block.block_id) {
                continue;
            }
            block.block_id = *id_map.get(&(block.block_id as i32)).unwrap_or(&-1) as usize;
            new_blocks.push(block);
        }
        self.blocks = new_blocks;
        self.header.footer_roots = self
            .header
            .footer_roots
            .iter()
            .filter_map(|root| id_map.get(root).copied())
            .filter(|root| *root >= 0)
            .collect();
        // FO4 crashes on an empty entry in this list when it copies the model.
        for block in &mut self.blocks {
            let Some(NifValue::Array(extra)) = block.get_field_mut("Extra Data List") else { continue };
            let before = extra.len();
            extra.retain(|id| !usize::try_from(id.as_i64()).is_ok_and(|id| remove.contains(&id)));
            if extra.len() < before {
                let left = extra.len() as u64;
                block.set_field("Num Extra Data List", NifValue::UInt(left));
            }
        }
        self.remap_refs(&id_map);
        self.rebuild_header();
    }

    pub fn convert_block_type(&mut self, block_id: usize, new_type: &str) -> Result<bool, String> {
        let Some(definition) = crate::schema::SCHEMA.get_niobject(new_type) else {
            return Err(format!("Unknown NIF block type: {new_type}"));
        };
        if definition.abstract_ {
            return Err(format!("Cannot convert to abstract block type: {new_type}"));
        }
        let Some(block) = self.blocks.get(block_id) else {
            return Err(format!("Block {block_id} does not exist"));
        };
        if block.type_name == new_type {
            return Ok(false);
        }
        let old_hierarchy = crate::schema::SCHEMA
            .get_type_hierarchy(&block.type_name)
            .into_iter()
            .collect::<HashSet<_>>();
        if !crate::schema::SCHEMA
            .get_type_hierarchy(new_type)
            .iter()
            .any(|type_name| old_hierarchy.contains(type_name))
        {
            return Err(format!(
                "{} and {new_type} do not share a NIF base type",
                block.type_name
            ));
        }
        let old_fields = block
            .fields
            .iter()
            .map(|(name, value)| (bare_name(name).to_string(), value.clone()))
            .collect::<HashMap<_, _>>();
        let mut new_fields = IndexMap::new();
        for field in crate::schema::SCHEMA.get_all_fields(new_type) {
            if field.is_abstract {
                continue;
            }
            new_fields.insert(
                field_key(field),
                old_fields
                    .get(field.name)
                    .cloned()
                    .unwrap_or_else(|| default_value_for_field(field, &crate::schema::SCHEMA)),
            );
        }
        let block = &mut self.blocks[block_id];
        block.type_name = new_type.to_string();
        block.fields = new_fields;
        block.original_bytes = None;
        block.original_content_hash = None;
        self.rebuild_header();
        Ok(true)
    }

    /// Rewrites Ref/Ptr values in every block through `id_map`. Refs missing from the map become `-1`; existing `-1` sentinels are kept.
    pub fn remap_refs(&mut self, id_map: &HashMap<i32, i32>) {
        let schema = &*crate::schema::SCHEMA;
        for block in self.blocks.iter_mut() {
            remap_block_refs(block, id_map, schema);
        }
    }

    pub fn get_hierarchy(&self) -> HashMap<i32, Vec<i32>> {
        let schema = &*crate::schema::SCHEMA;
        let mut out: HashMap<i32, Vec<i32>> = HashMap::with_capacity(self.blocks.len());
        for block in self.blocks.iter() {
            out.insert(block.block_id as i32, block.get_refs(schema));
        }
        out
    }

    pub fn find_blocks(&self, type_name: &str) -> Vec<usize> {
        let schema = &*crate::schema::SCHEMA;
        let mut out: Vec<usize> = Vec::new();
        for (i, block) in self.blocks.iter().enumerate() {
            if schema.is_subtype_of(&block.type_name, type_name) {
                out.push(i);
            }
        }
        out
    }

    pub fn get_block(&self, block_id: usize) -> Option<&NifBlock> {
        self.blocks.get(block_id)
    }

    /// Rebuilds `block_type_names`, `block_type_index`, `block_sizes` and `num_blocks` from `blocks`; call it after structural edits.
    pub fn rebuild_header(&mut self) {
        let mut names: Vec<String> = Vec::new();
        let mut indices: Vec<u16> = Vec::with_capacity(self.blocks.len());
        for block in self.blocks.iter() {
            let idx = match names.iter().position(|n| n == &block.type_name) {
                Some(i) => i,
                None => {
                    names.push(block.type_name.clone());
                    names.len() - 1
                }
            };
            indices.push(idx as u16);
        }
        self.header.block_type_names = names;
        self.header.block_type_index = indices;
        self.header.block_sizes = vec![0; self.blocks.len()];
        self.header.num_blocks = self.blocks.len() as u32;
    }
}

fn shift_refs_at_or_after(value: &mut NifValue, index: usize) {
    match value {
        NifValue::Ref(reference) if *reference >= index as i32 => *reference += 1,
        NifValue::Array(values) => {
            for value in values {
                shift_refs_at_or_after(value, index);
            }
        }
        NifValue::Struct(fields) => {
            for value in fields.values_mut() {
                shift_refs_at_or_after(value, index);
            }
        }
        _ => {}
    }
}

/// The schema name in a field key: `"Shader Flags 1:SK"` → `"Shader Flags 1"`. Only a tag with no space counts as
/// a suffix, because some schema names have a colon of their own (`"Interpolator: Translation"`).
pub(crate) fn bare_name(key: &str) -> &str {
    match key.rsplit_once(':') {
        Some((name, suffix)) if !suffix.contains(' ') => name,
        _ => key,
    }
}

impl NifFile {
    /// The string an entry of a sequence's `Controlled Blocks` calls `name` ("Node Name", "Controller Type"...). NIFs 10.2 to
    /// 20.1 store it as an offset into a string palette.
    pub fn sequence_entry_string(&self, entry: &IndexMap<String, NifValue>, name: &str) -> Result<String, String> {
        if let Some(NifValue::String(direct)) = entry.get(name).filter(|value| !matches!(value, NifValue::String(text) if text.is_empty())) {
            return Ok(direct.clone());
        }
        let Some(offset) = entry.get(&format!("{name} Offset")).map(|value| value.as_i64() as u32).filter(|offset| *offset != u32::MAX) else {
            return Ok(String::new());
        };
        let fail = || format!("Invalid string palette reference for {name} at {offset}");
        let Some(NifValue::String(palette)) = entry
            .get("String Palette")
            .and_then(|id| usize::try_from(id.as_i64()).ok())
            .and_then(|id| self.blocks.get(id))
            .filter(|block| block.type_name == "NiStringPalette")
            .and_then(|block| match block.get_field("Palette") {
                Some(NifValue::Struct(palette)) => palette.get("Palette"),
                _ => None,
            })
        else {
            return Err(fail());
        };
        let offset = offset as usize;
        let tail = palette.as_bytes().get(offset..).ok_or_else(fail)?;
        if offset != 0 && palette.as_bytes()[offset - 1] != 0 {
            return Err(fail());
        }
        let end = tail.iter().position(|byte| *byte == 0).ok_or_else(fail)?;
        String::from_utf8(tail[..end].to_vec()).map_err(|_| fail())
    }

    /// Gives every sequence entry its names as strings, the only form FO4 and the converter passes know. An entry that names no
    /// property or ID has no value there in FO4's models, not an empty text.
    pub(crate) fn resolve_sequence_palettes(&mut self) -> Result<(), String> {
        if self.header.version_packed > 0x14010000 {
            return Ok(());
        }
        for id in 0..self.blocks.len() {
            let Some(NifValue::Array(entries)) = self.blocks[id].get_field("Controlled Blocks") else { continue };
            let mut named = entries.clone();
            for entry in &mut named {
                let NifValue::Struct(fields) = entry else { continue };
                for name in ["Node Name", "Property Type", "Controller Type", "Controller ID", "Interpolator ID"] {
                    let text = self.sequence_entry_string(fields, name).map_err(|error| format!("block {id}: {error}"))?;
                    if !text.is_empty() {
                        fields.insert(name.to_string(), NifValue::String(text));
                    } else if name != "Node Name" {
                        fields.insert(name.to_string(), NifValue::Null);
                    }
                    fields.shift_remove(&format!("{name} Offset"));
                }
                fields.shift_remove("String Palette");
            }
            self.blocks[id].set_field("Controlled Blocks", NifValue::Array(named));
            self.blocks[id].fields.shift_remove("String Palette");
        }
        Ok(())
    }

    /// NIFs 10.1.0.x say in a field of its own what the flags say since: a controller manager drives this block.
    pub(crate) fn move_manager_controlled_into_flags(&mut self) {
        for block in &mut self.blocks {
            if block.fields.shift_remove("Manager Controlled").is_none_or(|managed| managed.as_i64() == 0) {
                continue;
            }
            let flags = match block.type_name.starts_with("NiBlend") {
                true => 1,
                false => block.get_field("Flags").map_or(0, NifValue::as_i64) as u64 | 1 << 5,
            };
            block.set_field("Flags", NifValue::UInt(flags));
        }
    }

    /// NetImmerse 3.3/4.x files (Oblivion's markers) as the 10.x+ blocks the conversion reads: the extra-data chain becomes the
    /// list, per-object velocity and bounding volume go, pointer-valued `Has` flags become 0/1, fields the old format lacks take
    /// their defaults, and a geometry root gets a node.
    pub(crate) fn upgrade_netimmerse_fields(&mut self) {
        if self.header.version_packed > 0x04020200 {
            return;
        }
        let extra_lists: Vec<Option<Vec<NifValue>>> = self.blocks.iter().map(|block| {
            let mut next = block.get_field("Extra Data")?.as_i64();
            let mut list = Vec::new();
            while let Some(extra) = usize::try_from(next).ok().and_then(|id| self.blocks.get(id)).filter(|_| list.len() < self.blocks.len()) {
                list.push(NifValue::Ref(next as i32));
                next = extra.get_field("Next Extra Data").map_or(-1, NifValue::as_i64);
            }
            Some(list)
        }).collect();
        for (block, extra_list) in self.blocks.iter_mut().zip(extra_lists) {
            for fdef in crate::schema::SCHEMA.get_all_fields(&block.type_name).into_iter().filter(|fdef| !fdef.is_abstract) {
                block.fields.entry(field_key(fdef)).or_insert_with(|| default_value_for_field(fdef, &crate::schema::SCHEMA));
            }
            if let Some(list) = extra_list {
                block.fields.shift_remove("Extra Data");
                block.set_field("Num Extra Data List", NifValue::UInt(list.len() as u64));
                block.set_field("Extra Data List", NifValue::Array(list));
            }
            for field in ["Velocity", "Has Bounding Volume", "Bounding Volume", "Next Extra Data"] {
                block.fields.shift_remove(field);
            }
            for field in ["Has Vertices", "Has Normals", "Has Vertex Colors", "Has UV"] {
                if let Some(value) = block.get_field(field).map(|value| value.as_i64() != 0) {
                    block.set_field(field, NifValue::Bool(value));
                }
            }
            if let Some(triangles) = block.get_field("Num Triangles").map(|count| count.as_i64() > 0) {
                block.set_field("Has Triangles", NifValue::Bool(triangles));
            }
        }
        if let Some(root) = self.header.footer_roots.first().and_then(|id| usize::try_from(*id).ok())
            && self.blocks.get(root).is_some_and(|block| block.get_field("Children").is_none())
        {
            let name = self.blocks[root].get_field("Name").cloned().unwrap_or(NifValue::String(String::new()));
            let node = self.add_block("NiNode", None);
            self.blocks[node].set_field("Name", name);
            self.blocks[node].set_field("Num Children", NifValue::UInt(1));
            self.blocks[node].set_field("Children", NifValue::Array(vec![NifValue::Ref(root as i32)]));
            self.header.footer_roots = vec![node as i32];
        }
    }
}

fn field_key(fdef: &crate::schema::FieldDef) -> String {
    match fdef.suffix {
        Some(suffix) => format!("{}:{}", fdef.name, suffix),
        None => fdef.name.to_string(),
    }
}

fn default_game_versions(game: &str) -> ((u8, u8, u8, u8), u32, u32) {
    let g = game.to_ascii_lowercase();
    match g.as_str() {
        "morrowind" | "tes3" => ((4, 0, 0, 2), 0, 0),
        "oblivion" | "tes4" => ((20, 0, 0, 5), 11, 11),
        "skyrim" | "tes5" => ((20, 2, 0, 7), 12, 83),
        "fo4" => ((20, 2, 0, 7), 12, 130),
        "skyrimse" => ((20, 2, 0, 7), 12, 100),
        "fo76" => ((20, 2, 0, 7), 12, 155),
        "starfield" => ((20, 2, 0, 7), 12, 170),
        "fo3" => ((20, 2, 0, 7), 11, 11),
        "fnv" => ((20, 2, 0, 7), 11, 34),
        _ => ((20, 2, 0, 7), 12, 130),
    }
}

pub(crate) fn default_value_for_field(
    fdef: &crate::schema::FieldDef,
    schema: &crate::schema::NifSchema,
) -> NifValue {
    if fdef.length.is_some() {
        return NifValue::Array(Vec::new());
    }
    if let Some(default) = fdef.default {
        if !default.is_empty() {
            return default_scalar_value(fdef.type_name, default);
        }
    }
    default_value_for_type(fdef.type_name, schema)
}

fn default_scalar_value(type_name: &str, default: &str) -> NifValue {
    let trimmed = default.trim().trim_matches('"');
    match type_name {
        "string" | "SizedString" | "SizedString16" | "HeaderString" | "LineString"
        | "NiFixedString" => NifValue::String(trimmed.to_string()),
        "char" => NifValue::Char(trimmed.chars().next().unwrap_or('\0').to_string()),
        "bool" => NifValue::Bool(matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )),
        "float" | "hfloat" | "normbyte" => trimmed
            .parse::<f64>()
            .map(NifValue::Float)
            .unwrap_or(NifValue::Float(0.0)),
        "Ref" | "Ptr" => trimmed
            .parse::<i32>()
            .map(NifValue::Ref)
            .unwrap_or(NifValue::Ref(-1)),
        _ => trimmed
            .parse::<i64>()
            .map(NifValue::Int)
            .unwrap_or_else(|_| default_value_for_type(type_name, &crate::schema::SCHEMA)),
    }
}

fn default_value_for_type(type_name: &str, schema: &crate::schema::NifSchema) -> NifValue {
    match type_name {
        "byte" | "ushort" | "uint" | "uint64" | "ulittle32" | "BlockTypeIndex" | "FileVersion"
        | "StringOffset" => NifValue::UInt(0),
        "sbyte" | "short" | "int" | "int64" => NifValue::Int(0),
        "float" | "hfloat" | "normbyte" => NifValue::Float(0.0),
        "bool" => NifValue::Bool(false),
        "Ref" | "Ptr" => NifValue::Ref(-1),
        "string" | "SizedString" | "SizedString16" | "HeaderString" | "LineString"
        | "NiFixedString" => NifValue::String(String::new()),
        "char" => NifValue::Char(String::new()),
        _ if schema.get_enum(type_name).is_some()
            || schema.get_bitflag(type_name).is_some()
            || schema.get_bitfield(type_name).is_some() =>
        {
            NifValue::UInt(0)
        }
        _ => match schema.get_struct(type_name) {
            Some(struct_def) => {
                let mut fields = IndexMap::new();
                for sf in struct_def.fields.iter() {
                    if sf.is_abstract || sf.length.is_some() {
                        continue;
                    }
                    fields.insert(field_key(sf), default_value_for_field(sf, schema));
                }
                NifValue::Struct(fields)
            }
            None => NifValue::Int(0),
        },
    }
}

fn is_ref_field(fdef: &crate::schema::FieldDef) -> bool {
    matches!(fdef.type_name, "Ref" | "Ptr") || matches!(fdef.template, Some("Ref") | Some("Ptr"))
}

fn collect_ref_scalars(value: &NifValue, out: &mut Vec<i32>) {
    match value {
        NifValue::Ref(r) if *r >= 0 => out.push(*r),
        NifValue::Int(i) if *i >= 0 => out.push(*i as i32),
        NifValue::UInt(u) => out.push(*u as i32),
        NifValue::Array(arr) => {
            for v in arr {
                match v {
                    NifValue::Ref(r) if *r >= 0 => out.push(*r),
                    NifValue::Int(i) if *i >= 0 => out.push(*i as i32),
                    NifValue::UInt(u) => out.push(*u as i32),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn collect_refs_from_value(
    value: &NifValue,
    fdef: &crate::schema::FieldDef,
    schema: &crate::schema::NifSchema,
    out: &mut Vec<i32>,
) {
    if is_ref_field(fdef) {
        collect_ref_scalars(value, out);
        return;
    }
    if !schema.struct_may_hold_refs(fdef.type_name) {
        return;
    }
    match value {
        NifValue::Struct(inner) => {
            collect_refs_from_struct(inner, fdef.type_name, schema, out);
        }
        NifValue::Array(arr) => {
            for item in arr {
                if let NifValue::Struct(inner) = item {
                    collect_refs_from_struct(inner, fdef.type_name, schema, out);
                }
            }
        }
        _ => {}
    }
}

fn collect_refs_from_struct(
    struct_val: &IndexMap<String, NifValue>,
    struct_type: &str,
    schema: &crate::schema::NifSchema,
    out: &mut Vec<i32>,
) {
    if schema.get_struct(struct_type).is_none() {
        return;
    }
    for (key, val) in struct_val.iter() {
        if let Some(sfdef) = schema.get_struct_field_by_name(struct_type, bare_name(key)) {
            collect_refs_from_value(val, sfdef, schema, out);
        }
    }
}

fn lookup_ref(v: i32, id_map: &HashMap<i32, i32>) -> i32 {
    if let Some(&mapped) = id_map.get(&v) {
        return mapped;
    }
    if v < 0 {
        return v;
    }
    -1
}

pub fn remap_block_refs(
    block: &mut NifBlock,
    id_map: &HashMap<i32, i32>,
    schema: &crate::schema::NifSchema,
) {
    let type_name = block.type_name.as_str();
    for (key, value) in block.fields.iter_mut() {
        if let Some(fdef) = schema.get_field_def_by_key(type_name, bare_name(key)) {
            remap_value(value, fdef, id_map, schema);
        }
    }
}

/// Remaps the refs in `value` in place. Only ref fields, structs that can hold refs and arrays whose first item
/// is such a struct are visited; a ref field's `UInt` values and nested arrays are left as they are.
fn remap_value(
    value: &mut NifValue,
    fdef: &crate::schema::FieldDef,
    id_map: &HashMap<i32, i32>,
    schema: &crate::schema::NifSchema,
) {
    if is_ref_field(fdef) {
        match value {
            NifValue::Ref(r) => *r = lookup_ref(*r, id_map),
            NifValue::Int(i) => *i = lookup_ref(*i as i32, id_map) as i64,
            NifValue::Array(arr) => {
                for v in arr.iter_mut() {
                    match v {
                        NifValue::Ref(r) => *r = lookup_ref(*r, id_map),
                        NifValue::Int(i) => *i = lookup_ref(*i as i32, id_map) as i64,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        return;
    }
    if !schema.struct_may_hold_refs(fdef.type_name) {
        return;
    }

    match value {
        NifValue::Struct(inner) => remap_struct(inner, fdef.type_name, id_map, schema),
        NifValue::Array(arr) if matches!(arr.first(), Some(NifValue::Struct(_))) => {
            for item in arr.iter_mut() {
                if let NifValue::Struct(inner) = item {
                    remap_struct(inner, fdef.type_name, id_map, schema);
                }
            }
        }
        _ => {}
    }
}

fn remap_struct(
    inner: &mut IndexMap<String, NifValue>,
    struct_type: &str,
    id_map: &HashMap<i32, i32>,
    schema: &crate::schema::NifSchema,
) {
    if schema.get_struct(struct_type).is_none() {
        return;
    }
    for (k, v) in inner.iter_mut() {
        if let Some(sfdef) = schema.get_struct_field_by_name(struct_type, bare_name(k)) {
            remap_value(v, sfdef, id_map, schema);
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReferencedAssetPaths {
    pub textures: Vec<String>,
    pub materials: Vec<String>,
}

fn norm(raw: &str, root: &str) -> Option<String> {
    let s = raw.trim().trim_matches('\0').trim();
    if s.is_empty() {
        return None;
    }
    let mut p = s
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_ascii_lowercase();
    if let Some((_, rest)) = p.split_once("/data/") {
        p = rest.to_string();
    } else if let Some(rest) = p.strip_prefix("data/") {
        p = rest.to_string();
    } else if let Some((_, rest)) = p.split_once(&format!("/{root}/")) {
        p = format!("{root}/{rest}");
    } else if p.contains(':') {
        return None;
    }
    if !p.starts_with(&format!("{root}/")) {
        p = format!("{root}/{p}");
    }
    Some(p)
}

impl NifFile {
    /// Texture-slot (`BSShaderTextureSet.Textures`), legacy inline texture (`File Name`) and external material (`Name` on a
    /// shader property) paths this NIF references, as lowercase forward-slash data-relative paths without empty strings or duplicates.
    pub fn referenced_asset_paths(&self) -> ReferencedAssetPaths {
        // Oblivion (20.0.0.5) names textures through NiTexturingProperty with the `_n` map implied: read the
        // texture sets the gamebryo converter builds from it.
        if self.header.version_packed <= 0x1400_0005 && self.blocks.iter().any(|b| b.type_name == "NiTexturingProperty") {
            let mut shaped = self.clone();
            if let Ok(bakes) = crate::tes_shield::prepare_oblivion(&mut shaped, true, None) {
                let mut out = shaped.shader_asset_paths();
                // A dark-layer bake is written by the conversion: the source depends on the two layers it multiplies.
                for bake in bakes {
                    out.textures.retain(|path| Some(path) != norm(&bake.texture, "textures").as_ref());
                    for layer in [bake.base, bake.dark].iter().filter_map(|layer| norm(layer, "textures")) {
                        if !out.textures.contains(&layer) {
                            out.textures.push(layer);
                        }
                    }
                }
                return out;
            }
        }
        self.shader_asset_paths()
    }

    fn shader_asset_paths(&self) -> ReferencedAssetPaths {
        let mut out = ReferencedAssetPaths::default();
        for block in &self.blocks {
            match block.type_name.as_str() {
                "BSShaderTextureSet" => {
                    if let Some(NifValue::Array(items)) = block.get_field("Textures") {
                        for item in items {
                            if let NifValue::String(p) = item {
                                if let Some(n) = norm(p, "textures") {
                                    if !out.textures.contains(&n) {
                                        out.textures.push(n);
                                    }
                                }
                            }
                        }
                    }
                }
                "TallGrassShaderProperty" | "BSShaderNoLightingProperty" | "BSSkyShaderProperty" => {
                    let field = if block.type_name == "BSSkyShaderProperty" { "Source Texture" } else { "File Name" };
                    if let Some(NifValue::String(path)) = block.get_field(field) {
                        if let Some(normalized) = norm(path, "textures") {
                            if !out.textures.contains(&normalized) {
                                out.textures.push(normalized);
                            }
                        }
                    }
                }
                "BSLightingShaderProperty" | "BSEffectShaderProperty" => {
                    let mut has_external_material = false;
                    if let Some(NifValue::String(name)) = block.get_field("Name") {
                        if let Some(n) = norm(name, "materials") {
                            let is_material = n.ends_with(".bgsm") || n.ends_with(".bgem") || n.ends_with(".mat");
                            if is_material && !out.materials.contains(&n) {
                                out.materials.push(n);
                            }
                            has_external_material = is_material;
                        }
                    }
                    if block.type_name == "BSEffectShaderProperty" && !has_external_material {
                        // FO76 nests the inline slots in Shader Property Data; FO4 stores them on the block.
                        let properties = match block.get_field("Shader Property Data") {
                            Some(NifValue::Struct(fields)) => fields,
                            _ => &block.fields,
                        };
                        for field in [
                            "Source Texture",
                            "Greyscale Texture",
                            "Env Map Texture",
                            "Normal Texture",
                            "Env Mask Texture",
                        ] {
                            if let Some(NifValue::String(path)) = properties.get(field).or_else(|| block.get_field(field)) {
                                if let Some(normalized) = norm(path, "textures") {
                                    if !out.textures.contains(&normalized) {
                                        out.textures.push(normalized);
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::SCHEMA;

    #[test]
    fn oblivion_dark_layer_depends_on_both_layers_it_bakes() {
        let mut nif = NifFile::new("oblivion");
        let layer = |nif: &mut NifFile, path: &str| {
            let texture = nif.add_block("NiSourceTexture", None);
            nif.blocks[texture].set_field("File Name", NifValue::String(path.into()));
            NifValue::Struct([("Source".into(), NifValue::Ref(texture as i32))].into_iter().collect())
        };
        let (base, dark) = (layer(&mut nif, "Textures\\Clutter\\Candle.dds"), layer(&mut nif, "Textures\\Clutter\\Evil.dds"));
        let shader = nif.add_block("NiTexturingProperty", None);
        nif.blocks[shader].set_field("Base Texture", base);
        nif.blocks[shader].set_field("Has Dark Texture", NifValue::Bool(true));
        nif.blocks[shader].set_field("Dark Texture", dark);
        let mut textures = nif.referenced_asset_paths().textures;
        textures.sort();
        assert_eq!(textures, ["textures/clutter/candle.dds", "textures/clutter/candle_n.dds", "textures/clutter/evil.dds"]);
    }

    /// Skyrim's star dome: its galaxy and constellations hang on sky shaders only.
    #[test]
    fn sky_shader_textures_are_referenced_by_both_readers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stars.nif");
        let mut nif = NifFile::new("skyrimse");
        let sky = nif.add_block("BSSkyShaderProperty", None);
        nif.blocks[sky].set_field("Source Texture", NifValue::String(r"textures\sky\SkyrimGalaxy.dds".into()));
        assert_eq!(nif.referenced_asset_paths().textures, ["textures/sky/skyrimgalaxy.dds"]);
        nif.rebuild_header();
        nif.save(Some(path.clone())).unwrap();
        assert_eq!(NifFile::load_referenced_asset_paths(&path).unwrap().textures, ["textures/sky/skyrimgalaxy.dds"]);
    }

    #[test]
    fn referenced_asset_paths_collect_materials_and_textures() {
        let mut nif = NifFile::new("fo76");
        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.fields.insert(
            "Name".to_string(),
            NifValue::String(
                r"C:\Projects\76\Build\PC\Materials\Landscape\Rocks\MtnTopCliff_Tiled01.BGSM"
                    .to_string(),
            ),
        );
        nif.blocks.push(shader);

        let refs = nif.referenced_asset_paths();

        assert_eq!(
            refs.materials,
            vec!["materials/landscape/rocks/mtntopcliff_tiled01.bgsm"]
        );

        let mut nif = NifFile::default();

        let mut shader = NifBlock::new(0, "BSLightingShaderProperty");
        shader.set_field(
            "Name",
            NifValue::String(
                "C:\\Projects\\Fallout4\\Build\\PC\\Data\\Materials\\Landscape\\Rock01.bgsm\0"
                    .to_string(),
            ),
        );
        nif.blocks.push(shader);

        let mut texset = NifBlock::new(1, "BSShaderTextureSet");
        texset.set_field(
            "Textures",
            NifValue::Array(vec![
                NifValue::String("Textures\\Landscape\\Rock01_d.dds".to_string()),
                NifValue::String("Landscape\\Rock01_n.dds".to_string()),
                NifValue::String(
                    "C:\\Projects\\76\\Build\\PC\\Data\\Textures\\Landscape\\Rock01_s.dds"
                        .to_string(),
                ),
                NifValue::String(String::new()),
            ]),
        );
        nif.blocks.push(texset);

        let refs = nif.referenced_asset_paths();
        assert_eq!(
            refs.materials,
            vec!["materials/landscape/rock01.bgsm".to_string()]
        );
        assert_eq!(
            refs.textures,
            vec![
                "textures/landscape/rock01_d.dds".to_string(),
                "textures/landscape/rock01_n.dds".to_string(),
                "textures/landscape/rock01_s.dds".to_string(),
            ]
        );

        let mut nif = NifFile::new("fnv");
        let mut shader = NifBlock::new(0, "TallGrassShaderProperty");
        shader.set_field(
            "File Name",
            NifValue::String("textures\\landscape\\grass\\GrassWastelandComp01.dds".to_string()),
        );
        nif.blocks.push(shader);

        let refs = nif.referenced_asset_paths();

        assert_eq!(
            refs.textures,
            vec!["textures/landscape/grass/grasswastelandcomp01.dds"]
        );

        let mut nif = NifFile::new("fnv");
        let mut shader = NifBlock::new(0, "BSShaderNoLightingProperty");
        shader.set_field(
            "File Name",
            NifValue::String("textures\\effects\\FXDustSmallGen01.dds".to_string()),
        );
        nif.blocks.push(shader);

        let refs = nif.referenced_asset_paths();

        assert_eq!(refs.textures, vec!["textures/effects/fxdustsmallgen01.dds"]);
    }

    #[test]
    fn refs_in_field_names_with_a_colon_follow_removed_blocks() {
        const FIELDS: [&str; 3] = ["Interpolator: Translation", "Interpolator: Roll", "Interpolator: Scale"];
        let mut nif = NifFile::default();
        nif.add_block("NiNode", None); // 0 - removed
        let look_at = nif.add_block("NiLookAtInterpolator", None); // 1 -> 0
        nif.add_block("NiPoint3Interpolator", None); // 2 -> 1
        nif.add_block("NiFloatInterpolator", None); // 3 -> 2
        nif.add_block("NiFloatInterpolator", None); // 4 -> 3
        for (field, target) in FIELDS.into_iter().zip(2..) {
            assert!(nif.blocks[look_at].fields.contains_key(field), "{field} is a NiLookAtInterpolator key");
            nif.blocks[look_at].fields.insert(field.to_string(), NifValue::Ref(target));
        }

        nif.remove_blocks(&[0]);

        let refs = FIELDS.map(|field| nif.blocks[0].fields.get(field).cloned());
        assert_eq!(refs, [Some(NifValue::Ref(1)), Some(NifValue::Ref(2)), Some(NifValue::Ref(3))]);
        assert_eq!(nif.blocks[0].get_refs(&crate::schema::SCHEMA), vec![1, 2, 3]);
    }

    /// Reference ref walk and remap: per-call field maps, every value cloned and rebuilt.
    mod reference {
        use super::super::*;
        use crate::schema::{FieldDef, NifSchema};

        fn field_def_map<'a>(all_fields: &[&'a FieldDef]) -> HashMap<String, &'a FieldDef> {
            let mut map = HashMap::new();
            for f in all_fields.iter().copied() {
                map.insert(f.name.to_string(), f);
                if let Some(suffix) = f.suffix {
                    map.insert(format!("{}:{suffix}", f.name), f);
                }
            }
            map
        }

        fn refs_from_value(
            value: &NifValue,
            fdef: &FieldDef,
            schema: &NifSchema,
            out: &mut Vec<i32>,
        ) {
            if is_ref_field(fdef) {
                collect_ref_scalars(value, out);
                return;
            }
            let items: &[NifValue] = match value {
                NifValue::Array(arr) => arr,
                other => std::slice::from_ref(other),
            };
            for item in items {
                let NifValue::Struct(inner) = item else {
                    continue;
                };
                let Some(sdef) = schema.get_struct(fdef.type_name) else {
                    continue;
                };
                let map: HashMap<&str, &FieldDef> =
                    sdef.fields.iter().map(|f| (f.name, f)).collect();
                for (key, val) in inner {
                    if let Some(&sfdef) = map.get(bare_name(key)) {
                        refs_from_value(val, sfdef, schema, out);
                    }
                }
            }
        }

        pub fn get_refs(block: &NifBlock, schema: &NifSchema) -> Vec<i32> {
            let map = field_def_map(schema.get_all_fields(&block.type_name));
            let mut out = Vec::new();
            for (name, value) in &block.fields {
                if let Some(&fdef) = map.get(name.as_str()) {
                    refs_from_value(value, fdef, schema, &mut out);
                }
            }
            out
        }

        fn remap_value(
            value: &NifValue,
            fdef: &FieldDef,
            id_map: &HashMap<i32, i32>,
            schema: &NifSchema,
        ) -> NifValue {
            let remap_scalar = |v: &NifValue| match v {
                NifValue::Ref(r) => NifValue::Ref(lookup_ref(*r, id_map)),
                NifValue::Int(i) => NifValue::Int(lookup_ref(*i as i32, id_map) as i64),
                other => other.clone(),
            };
            if is_ref_field(fdef) {
                return match value {
                    NifValue::Array(arr) => NifValue::Array(arr.iter().map(remap_scalar).collect()),
                    other => remap_scalar(other),
                };
            }
            let remap_struct = |inner: &IndexMap<String, NifValue>| -> Option<NifValue> {
                let sdef = schema.get_struct(fdef.type_name)?;
                let map: HashMap<&str, &FieldDef> =
                    sdef.fields.iter().map(|f| (f.name, f)).collect();
                Some(NifValue::Struct(
                    inner
                        .iter()
                        .map(|(k, v)| {
                            let nv = match map.get(bare_name(k)) {
                                Some(&sfdef) => remap_value(v, sfdef, id_map, schema),
                                None => v.clone(),
                            };
                            (k.clone(), nv)
                        })
                        .collect(),
                ))
            };
            match value {
                NifValue::Struct(inner) => remap_struct(inner).unwrap_or_else(|| value.clone()),
                NifValue::Array(arr) if matches!(arr.first(), Some(NifValue::Struct(_))) => {
                    if schema.get_struct(fdef.type_name).is_none() {
                        return value.clone();
                    }
                    NifValue::Array(
                        arr.iter()
                            .map(|item| match item {
                                NifValue::Struct(inner) => remap_struct(inner).unwrap(),
                                other => other.clone(),
                            })
                            .collect(),
                    )
                }
                other => other.clone(),
            }
        }

        pub fn remap_block_refs(
            block: &mut NifBlock,
            id_map: &HashMap<i32, i32>,
            schema: &NifSchema,
        ) {
            let map = field_def_map(schema.get_all_fields(&block.type_name));
            let keys: Vec<String> = block.fields.keys().cloned().collect();
            for key in keys {
                let Some(&fdef) = map.get(bare_name(&key)) else {
                    continue;
                };
                let current = block.fields[&key].clone();
                block
                    .fields
                    .insert(key, remap_value(&current, fdef, id_map, schema));
            }
        }
    }

    /// Synthetic scene graphs for three games: node subtrees that point at extra data and a controller, which points
    /// back at its node, so refs run in every direction the remap has to follow.
    fn fixture_nifs() -> Vec<(&'static str, NifFile)> {
        let reference = |id: usize| NifValue::Ref(id as i32);
        ["fo4", "fnv", "skyrimse"]
            .into_iter()
            .map(|game| {
                let mut nif = NifFile::new(game);
                let mut root_children = Vec::new();
                for group in 0..8 {
                    let extra = nif.add_block(
                        "NiStringExtraData",
                        Some(IndexMap::from([("Name".to_string(), NifValue::String(format!("note{group}")))])),
                    );
                    let controller = nif.add_block("NiTransformController", None);
                    let node = nif.add_block(
                        "NiNode",
                        Some(IndexMap::from([
                            ("Name".to_string(), NifValue::String(format!("Group{group}"))),
                            ("Num Extra Data List".to_string(), NifValue::UInt(1)),
                            ("Extra Data List".to_string(), NifValue::Array(vec![reference(extra)])),
                            ("Controller".to_string(), reference(controller)),
                        ])),
                    );
                    nif.blocks[controller].set_field("Target", reference(node));
                    root_children.push(reference(node));
                }
                nif.blocks[0].set_field("Num Children", NifValue::UInt(root_children.len() as u64));
                nif.blocks[0].set_field("Children", NifValue::Array(root_children));
                (game, nif)
            })
            .collect()
    }

    /// Matches the per-call-map reference, including the written bytes after removing blocks from the front, middle and back.
    #[test]
    fn ref_walk_and_in_place_remap_match_the_rebuilding_versions() {
        for (path, nif) in fixture_nifs() {
            let mut total_refs = 0;
            for block in &nif.blocks {
                let refs = block.get_refs(&SCHEMA);
                assert_eq!(
                    refs,
                    reference::get_refs(block, &SCHEMA),
                    "{path} block {}",
                    block.block_id
                );
                total_refs += refs.len();
                let ref_fields: Vec<i32> = block
                    .get_all_ref_fields(&SCHEMA)
                    .into_iter()
                    .flat_map(|(_, ids)| ids)
                    .collect();
                assert!(
                    ref_fields.iter().all(|id| refs.contains(id)),
                    "{path} block {}",
                    block.block_id
                );
            }
            assert!(
                total_refs > nif.blocks.len() / 2,
                "{path}: only {total_refs} refs"
            );

            let n = nif.blocks.len();
            for remove in [
                vec![0],
                vec![n / 2],
                vec![n - 1],
                (0..n).step_by(5).collect::<Vec<_>>(),
            ] {
                let mut id_map: HashMap<i32, i32> = HashMap::new();
                let mut next = 0;
                for id in 0..n {
                    if remove.contains(&id) {
                        id_map.insert(id as i32, -1);
                    } else {
                        id_map.insert(id as i32, next);
                        next += 1;
                    }
                }
                let mut expected = nif.clone();
                for block in &mut expected.blocks {
                    reference::remap_block_refs(block, &id_map, &SCHEMA);
                }
                let mut actual = nif.clone();
                actual.remap_refs(&id_map);
                for (a, e) in actual.blocks.iter().zip(&expected.blocks) {
                    assert_eq!(
                        format!("{:?}", a.fields),
                        format!("{:?}", e.fields),
                        "{path} remove {remove:?}"
                    );
                }

                let mut removed = nif.clone();
                removed.remove_blocks(&remove);
                let mut expected_removed = nif.clone();
                expected_removed.blocks = expected
                    .blocks
                    .into_iter()
                    .filter(|b| !remove.contains(&b.block_id))
                    .collect();
                for (new_id, block) in expected_removed.blocks.iter_mut().enumerate() {
                    block.block_id = new_id;
                    if block.get_field("Extra Data List") == Some(&NifValue::Array(vec![NifValue::Ref(-1)])) {
                        block.set_field("Num Extra Data List", NifValue::UInt(0));
                        block.set_field("Extra Data List", NifValue::Array(Vec::new()));
                    }
                }
                expected_removed.header.footer_roots = nif
                    .header
                    .footer_roots
                    .iter()
                    .filter_map(|root| id_map.get(root).copied())
                    .filter(|root| *root >= 0)
                    .collect();
                expected_removed.rebuild_header();
                assert_eq!(
                    removed.to_bytes().unwrap(),
                    expected_removed.to_bytes().unwrap(),
                    "{path} remove {remove:?}"
                );
            }
        }
    }

    /// `BSLightingShaderMaterialBase::LoadBinary` reads Backlight Power only after a Rimlight Power of
    /// FLT_MAX. A block that writes it after any other value shifts the rest of the file by four
    /// bytes: the game then reads the texture set's count from the wrong place and hangs.
    #[test]
    fn fo4_lighting_shader_writes_backlight_only_after_flt_max_rimlight() {
        let shader_with = |rimlight: f64| {
            let mut nif = NifFile::new("fo4");
            let shader = nif.add_block("BSLightingShaderProperty", None);
            nif.blocks[shader].set_field("Rimlight Power", NifValue::Float(rimlight));
            nif.blocks[shader].set_field("Fresnel Power", NifValue::Float(7.0));
            let bytes = nif.to_bytes().expect("serialize");
            let parsed = NifFile::from_bytes(&bytes, None).expect("parse");
            (parsed.header.block_sizes[shader], parsed.blocks[shader].get_field("Fresnel Power").cloned())
        };
        let (off_size, off_fresnel) = shader_with(f32::MAX as f64);
        let (rim_size, rim_fresnel) = shader_with(2.0);
        assert_eq!(off_size, rim_size + 4);
        assert_eq!(off_fresnel, Some(NifValue::Float(7.0)));
        assert_eq!(rim_fresnel, Some(NifValue::Float(7.0)));
    }

    #[test]
    fn retarget_loader_keeps_raw_metadata_when_header_already_matches() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("fo4_donor.nif");
        let mut source = NifFile::new("fo4");
        source.blocks[0].set_field("Name", NifValue::String("Nonempty donor root".into()));
        let source_bytes = source.to_bytes().unwrap();
        std::fs::write(&path, &source_bytes).unwrap();

        let mut parsed = NifFile::load_for_header_retarget(&path, "fo4").unwrap();
        assert!(parsed.blocks.iter().all(|block| block.original_bytes.is_some()));
        assert!(
            parsed
                .blocks
                .iter()
                .all(|block| block.original_content_hash.is_some())
        );
        assert!(!parsed.header.strings.is_empty());
        assert_eq!(parsed.to_bytes().unwrap(), source_bytes);
    }

    #[test]
    fn retarget_loader_uses_lean_decode_when_header_will_change() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("fo76_source.nif");
        let mut source = NifFile::new("fo76");
        source.add_block(
            "bhkPhysicsSystem",
            Some(IndexMap::from([(
                "Binary Data".to_string(),
                crate::cloth::bytes_to_byte_array(&[0, 1, 127, 255]),
            )])),
        );
        std::fs::write(&path, source.to_bytes().unwrap()).unwrap();

        let parsed = NifFile::load_for_header_retarget(&path, "fo4").unwrap();
        assert!(parsed.blocks.iter().all(|block| block.original_bytes.is_none()));
        assert!(
            parsed
                .blocks
                .iter()
                .all(|block| block.original_content_hash.is_none())
        );
        let binary_data = parsed
            .blocks
            .iter()
            .find(|block| block.type_name == "bhkPhysicsSystem")
            .and_then(|block| block.get_field("Binary Data"))
            .expect("Binary Data");
        assert!(matches!(
            binary_data,
            NifValue::Struct(fields) if matches!(fields.get("Data"), Some(NifValue::Bytes(data)) if data == &[0, 1, 127, 255])
        ));
    }

    #[test]
    fn legacy_file_without_an_endian_byte_reads_as_little_endian() {
        let mut nif = NifFile::new("oblivion");
        nif.header.version = (10, 0, 1, 0);
        nif.header.version_packed = 0x0A00_0100;
        let node = nif.add_block("NiNode", None);
        nif.header.footer_roots = vec![node as i32];
        let bytes = nif.to_bytes().unwrap();

        let mut read = NifFile::from_bytes(&bytes, None).unwrap();
        assert_eq!(read.header.endian_type, 1, "10.0.1.0 files have no endian byte and are little-endian");

        // Moving it to a version that stores the byte must not turn it big-endian.
        read.header.version = (20, 0, 0, 4);
        read.header.version_packed = 0x1400_0004;
        let upgraded = NifFile::from_bytes(&read.to_bytes().unwrap(), None).unwrap();
        assert_eq!(upgraded.header.endian_type, 1);
    }

    #[test]
    fn netimmerse_blocks_take_the_10x_field_forms() {
        let mut nif = NifFile::new("oblivion");
        nif.header.version_packed = 0x04000002;
        let shape = nif.add_block("NiTriShape", None);
        let (first, second) = (nif.add_block("NiStringExtraData", None), nif.add_block("NiStringExtraData", None));
        nif.header.footer_roots = vec![shape as i32];
        let set = |nif: &mut NifFile, id: usize, fields: &[(&str, NifValue)]| {
            for (name, value) in fields {
                nif.blocks[id].set_field(name, value.clone());
            }
        };
        set(&mut nif, shape, &[("Name", NifValue::String("GeoSphere01".into())), ("Extra Data", NifValue::Ref(first as i32)), ("Velocity", NifValue::Null)]);
        set(&mut nif, first, &[("Next Extra Data", NifValue::Ref(second as i32))]);
        set(&mut nif, second, &[("Next Extra Data", NifValue::Ref(-1))]);
        let data = nif.add_block("NiTriShapeData", None);
        set(&mut nif, data, &[("Has Vertices", NifValue::UInt(0x0A1B2C3D)), ("Has Normals", NifValue::UInt(0)), ("Num Triangles", NifValue::UInt(2))]);

        nif.upgrade_netimmerse_fields();
        let shape_block = &nif.blocks[shape];
        assert_eq!(shape_block.get_field("Extra Data List"), Some(&NifValue::Array(vec![NifValue::Ref(first as i32), NifValue::Ref(second as i32)])));
        assert!(shape_block.get_field("Extra Data").is_none() && shape_block.get_field("Velocity").is_none());
        assert!(nif.blocks[first].get_field("Next Extra Data").is_none());
        assert_eq!(nif.blocks[data].get_field("Has Vertices"), Some(&NifValue::Bool(true)));
        assert_eq!(nif.blocks[data].get_field("Has Normals"), Some(&NifValue::Bool(false)));
        assert_eq!(nif.blocks[data].get_field("Has Triangles"), Some(&NifValue::Bool(true)));
        let root = nif.header.footer_roots[0] as usize;
        assert_eq!(nif.blocks[root].type_name, "NiNode");
        assert_eq!(nif.blocks[root].get_field("Name"), Some(&NifValue::String("GeoSphere01".into())));
        assert_eq!(nif.blocks[root].get_field("Children"), Some(&NifValue::Array(vec![NifValue::Ref(shape as i32)])));
    }
}
