//! `NifFile` accessors shared by the editor, renderer and operations.

use std::collections::{HashMap, HashSet};

use super::access::{array, field, field_num, num, ref_id, ref_list, rotation_rows, vec3_lenient};
use crate::model::{NifBlock, NifFile, NifValue};
use crate::schema::{FieldDef, NifSchema, SCHEMA};

/// Local-to-parent transform: `v' = scale * (rotation * v) + translation`. `rotation[row][col]` is the matrix the engine
/// applies to column vectors, i.e. the transpose of the `m{row}{col}` layout stored in the file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transform {
    pub rotation: [[f64; 3]; 3],
    pub translation: [f64; 3],
    pub scale: f64,
}

impl Transform {
    pub const IDENTITY: Transform = Transform {
        rotation: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        translation: [0.0; 3],
        scale: 1.0,
    };

    pub fn from_block(block: &NifBlock) -> Transform {
        let rows = rotation_rows(block.get_field("Rotation"));
        let mut rotation = [[0.0; 3]; 3];
        for (i, row) in rows.iter().enumerate() {
            for (j, cell) in row.iter().enumerate() {
                rotation[j][i] = *cell;
            }
        }
        Transform {
            rotation,
            translation: vec3_lenient(block.get_field("Translation")),
            // A zero scale reads as one.
            scale: match block.get_field("Scale").and_then(num) {
                Some(s) if s != 0.0 => s,
                _ => 1.0,
            },
        }
    }

    pub fn apply(&self, v: [f64; 3]) -> [f64; 3] {
        let r = &self.rotation;
        [
            self.scale * (r[0][0] * v[0] + r[0][1] * v[1] + r[0][2] * v[2]) + self.translation[0],
            self.scale * (r[1][0] * v[0] + r[1][1] * v[1] + r[1][2] * v[2]) + self.translation[1],
            self.scale * (r[2][0] * v[0] + r[2][1] * v[1] + r[2][2] * v[2]) + self.translation[2],
        ]
    }

    /// `self` is the parent, `child` is expressed in the parent's space.
    pub fn compose(&self, child: &Transform) -> Transform {
        let (a, b) = (&self.rotation, &child.rotation);
        let mut rotation = [[0.0; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                rotation[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
            }
        }
        Transform {
            rotation,
            translation: self.apply(child.translation),
            scale: self.scale * child.scale,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HierarchyNode {
    pub id: usize,
    pub type_name: String,
    pub name: String,
    pub children: Vec<HierarchyNode>,
}

impl NifFile {
    /// Block index stored in a Ref/Ptr field, `None` when unset or out of range.
    pub fn ref_index(&self, block_id: usize, field_name: &str) -> Option<usize> {
        let value = self.blocks.get(block_id)?.get_field(field_name)?;
        let id = ref_id(value);
        (id >= 0 && (id as usize) < self.blocks.len()).then_some(id as usize)
    }

    pub fn string_at(&self, index: i64) -> Option<&str> {
        usize::try_from(index)
            .ok()
            .and_then(|i| self.header.strings.get(i))
            .map(String::as_str)
    }

    /// Index of `s` in the header string table, appending it when absent.
    pub fn add_string(&mut self, s: &str) -> usize {
        if let Some(index) = self.header.strings.iter().position(|x| x == s) {
            return index;
        }
        self.header.strings.push(s.to_string());
        let length = s.chars().count() as u32;
        if length > self.header.max_string_length {
            self.header.max_string_length = length;
        }
        self.header.strings.len() - 1
    }

    /// Blocks directly referenced by `block_id`, in field order.
    pub fn get_children(&self, block_id: usize) -> Vec<usize> {
        let Some(block) = self.blocks.get(block_id) else {
            return Vec::new();
        };
        block
            .get_refs(&SCHEMA)
            .into_iter()
            .filter(|r| *r >= 0 && (*r as usize) < self.blocks.len())
            .map(|r| r as usize)
            .collect()
    }

    /// Parent of every block listed in a `Children` array (last parent wins).
    pub fn parent_map(&self) -> HashMap<usize, usize> {
        let mut parents = HashMap::new();
        for block in &self.blocks {
            for child in ref_list(block.get_field("Children")) {
                if child >= 0 {
                    parents.insert(child as usize, block.block_id);
                }
            }
        }
        parents
    }

    pub fn world_transform(&self, block_id: usize) -> Transform {
        self.world_transform_in(&self.parent_map(), block_id)
    }

    /// [`Self::world_transform`] with `parents` from [`Self::parent_map`], which walks every block:
    /// for a caller that asks about many blocks while no `Children` list changes.
    pub fn world_transform_in(&self, parents: &HashMap<usize, usize>, block_id: usize) -> Transform {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut current = Some(block_id);
        while let Some(id) = current {
            if !seen.insert(id) {
                break;
            }
            chain.push(id);
            current = parents.get(&id).copied();
        }
        chain.reverse();
        chain
            .into_iter()
            .filter_map(|id| self.blocks.get(id))
            .fold(Transform::IDENTITY, |world, block| {
                world.compose(&Transform::from_block(block))
            })
    }

    /// Bone names of a skinned shape, in `BSSkin::Instance` bone order.
    pub fn skin_bone_names(&self, shape_id: usize) -> Vec<String> {
        let Some(shape) = self.blocks.get(shape_id) else {
            return Vec::new();
        };
        let skin = ["Skin Instance", "Skin"]
            .into_iter()
            .filter_map(|name| shape.get_field(name).map(ref_id))
            .find(|id| *id >= 0);
        let Some(skin) = skin.and_then(|id| self.blocks.get(id as usize)) else {
            return Vec::new();
        };
        let mut names = Vec::new();
        for bone in ref_list(skin.get_field("Bones")) {
            if bone < 0 {
                names.push(format!("Bone_{}", names.len()));
                continue;
            }
            let Some(block) = self.blocks.get(bone as usize) else {
                continue;
            };
            let name = match block.get_field("Name") {
                Some(NifValue::String(s)) | Some(NifValue::Char(s)) if !s.is_empty() => s.clone(),
                Some(NifValue::Int(i)) => self
                    .string_at(*i)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Bone_{bone}")),
                _ => format!("Bone_{bone}"),
            };
            names.push(name);
        }
        names
    }

    pub fn skin_inverse_binds(&self, shape_id: usize) -> Vec<Transform> {
        let Some(shape) = self.blocks.get(shape_id) else {
            return Vec::new();
        };
        let Some(skin) = self.ref_index(shape_id, "Skin") else {
            return Vec::new();
        };
        let Some(data) = self.ref_index(skin, "Data").and_then(|d| self.blocks.get(d)) else {
            let _ = shape;
            return Vec::new();
        };
        array(data.get_field("Bone List"))
            .iter()
            .map(|bone| {
                let rows = rotation_rows(field(bone, "Rotation"));
                let mut rotation = [[0.0; 3]; 3];
                for (i, row) in rows.iter().enumerate() {
                    for (j, cell) in row.iter().enumerate() {
                        rotation[j][i] = *cell;
                    }
                }
                Transform {
                    rotation,
                    translation: vec3_lenient(field(bone, "Translation")),
                    scale: field_num(bone, "Scale").unwrap_or(1.0),
                }
            })
            .collect()
    }

    /// Scene graph from the footer roots, each block expanded once.
    pub fn hierarchy_tree(&self) -> Vec<HierarchyNode> {
        let schema = &*SCHEMA;
        let mut visited = HashSet::new();
        let mut roots = Vec::new();

        let mut root_ids: Vec<usize> = if self.header.footer_roots.is_empty() {
            if self.blocks.is_empty() { vec![] } else { vec![0] }
        } else {
            self.header
                .footer_roots
                .iter()
                .filter(|r| **r >= 0 && (**r as usize) < self.blocks.len())
                .map(|r| *r as usize)
                .collect()
        };
        if root_ids.is_empty() && !self.blocks.is_empty() {
            root_ids.push(0);
        }
        for id in root_ids {
            if let Some(node) = self.build_tree(id, schema, &mut visited) {
                roots.push(node);
            }
        }
        if roots.is_empty() && !self.blocks.is_empty() {
            let referenced: HashSet<i32> = self
                .blocks
                .iter()
                .flat_map(|b| b.get_refs(schema))
                .collect();
            for block in &self.blocks {
                if !referenced.contains(&(block.block_id as i32))
                    && let Some(node) = self.build_tree(block.block_id, schema, &mut visited)
                {
                    roots.push(node);
                }
            }
        }
        if roots.is_empty()
            && !self.blocks.is_empty()
            && let Some(node) = self.build_tree(0, schema, &mut visited)
        {
            roots.push(node);
        }
        roots
    }

    fn build_tree(
        &self,
        id: usize,
        schema: &NifSchema,
        visited: &mut HashSet<usize>,
    ) -> Option<HierarchyNode> {
        if id >= self.blocks.len() || !visited.insert(id) {
            return None;
        }
        let block = &self.blocks[id];
        let children = block
            .get_refs(schema)
            .into_iter()
            .filter(|r| *r >= 0)
            .filter_map(|r| self.build_tree(r as usize, schema, visited))
            .collect();
        Some(HierarchyNode {
            id,
            type_name: block.type_name.clone(),
            name: super::access::string_field(block, "Name"),
            children,
        })
    }

    pub(crate) fn register_block(&mut self, mut block: NifBlock) -> usize {
        let id = self.blocks.len();
        block.block_id = id;
        let type_name = block.type_name.clone();
        self.blocks.push(block);
        if !self.header.block_type_names.contains(&type_name) {
            self.header.block_type_names.push(type_name.clone());
        }
        let type_index = self
            .header
            .block_type_names
            .iter()
            .position(|n| *n == type_name)
            .unwrap_or(0) as u16;
        self.header.block_type_index.push(type_index);
        self.header.block_sizes.push(0);
        self.header.num_blocks = self.blocks.len() as u32;
        id
    }

    /// `add_block` with zero defaults: every concrete field present at
    /// its type's zero value (not the schema's XML default).
    pub fn add_block_zeroed(
        &mut self,
        type_name: &str,
        fields: impl IntoIterator<Item = (&'static str, NifValue)>,
    ) -> usize {
        let mut block = NifBlock::new(self.blocks.len(), type_name);
        for fdef in SCHEMA.get_all_fields(type_name) {
            if !fdef.is_abstract {
                block
                    .fields
                    .insert(fdef.name.to_string(), zero_default(fdef, &SCHEMA));
            }
        }
        for (name, value) in fields {
            block.set_field(name, value);
        }
        self.register_block(block)
    }
}

fn zero_struct(entries: &[(&str, f64)]) -> NifValue {
    NifValue::Struct(
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), NifValue::Float(*v)))
            .collect(),
    )
}

fn zero_int_struct(entries: &[(&str, u64)]) -> NifValue {
    NifValue::Struct(
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), NifValue::UInt(*v)))
            .collect(),
    )
}

pub fn zero_default(fdef: &FieldDef, schema: &NifSchema) -> NifValue {
    if fdef.length.is_some() {
        return NifValue::Array(Vec::new());
    }
    let type_name = fdef.type_name;
    match type_name {
        "Color3" => return zero_struct(&[("r", 0.0), ("g", 0.0), ("b", 0.0)]),
        "ByteColor3" => return zero_int_struct(&[("r", 0), ("g", 0), ("b", 0)]),
        "Color4" => return zero_struct(&[("r", 0.0), ("g", 0.0), ("b", 0.0), ("a", 1.0)]),
        "ByteColor4" => return zero_int_struct(&[("r", 0), ("g", 0), ("b", 0), ("a", 255)]),
        "ByteColor4BGRA" => return zero_int_struct(&[("b", 0), ("g", 0), ("r", 0), ("a", 255)]),
        "Vector3" => return zero_struct(&[("x", 0.0), ("y", 0.0), ("z", 0.0)]),
        "Vector4" => return zero_struct(&[("x", 0.0), ("y", 0.0), ("z", 0.0), ("w", 0.0)]),
        "Quaternion" => return zero_struct(&[("w", 1.0), ("x", 0.0), ("y", 0.0), ("z", 0.0)]),
        "TexCoord" => return zero_struct(&[("u", 0.0), ("v", 0.0)]),
        "Matrix33" => {
            return zero_struct(&[
                ("m11", 1.0),
                ("m12", 0.0),
                ("m13", 0.0),
                ("m21", 0.0),
                ("m22", 1.0),
                ("m23", 0.0),
                ("m31", 0.0),
                ("m32", 0.0),
                ("m33", 1.0),
            ]);
        }
        "uint" | "int" | "ushort" | "short" | "byte" | "sbyte" | "int64" | "uint64"
        | "ulittle32" | "BlockTypeIndex" | "FileVersion" | "StringOffset" => {
            return NifValue::UInt(0);
        }
        "float" | "hfloat" | "normbyte" => return NifValue::Float(0.0),
        "bool" => return NifValue::Bool(false),
        "Ref" | "Ptr" => return NifValue::Ref(-1),
        "string" | "SizedString" | "SizedString16" | "HeaderString" | "LineString" | "char"
        | "NiFixedString" => return NifValue::String(String::new()),
        _ => {}
    }
    if let Some(definition) = schema.get_struct(type_name) {
        return NifValue::Struct(
            definition
                .fields
                .iter()
                .filter(|f| !f.is_abstract && f.length.is_none())
                .map(|f| (f.name.to_string(), zero_default(f, schema)))
                .collect(),
        );
    }
    NifValue::UInt(0)
}

#[derive(Debug, Clone, PartialEq)]
enum PathToken {
    Index(usize),
    Key(String),
}

/// `Colors[0]`, `Info.Center[1]` -> base field name and the steps below it.
fn split_field_path(name: &str) -> Option<(&str, Vec<PathToken>)> {
    let first = [name.find('['), name.find('.')].into_iter().flatten().min()?;
    if first == 0 {
        return None;
    }
    let base = &name[..first];
    let mut tokens = Vec::new();
    let mut rest = &name[first..];
    while !rest.is_empty() {
        if let Some(tail) = rest.strip_prefix('[') {
            let close = tail.find(']')?;
            let digits = &tail[..close];
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            tokens.push(PathToken::Index(digits.parse().ok()?));
            rest = &tail[close + 1..];
        } else if let Some(tail) = rest.strip_prefix('.') {
            let mut chars = tail.char_indices();
            match chars.next() {
                Some((_, c)) if c.is_ascii_alphabetic() || c == '_' => {}
                _ => return None,
            }
            let end = chars
                .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_' || *c == ' '))
                .map_or(tail.len(), |(i, _)| i);
            tokens.push(PathToken::Key(tail[..end].to_string()));
            rest = &tail[end..];
        } else {
            return None;
        }
    }
    (!tokens.is_empty()).then_some((base, tokens))
}

fn nested_get<'a>(value: &'a NifValue, path: &[PathToken]) -> Option<&'a NifValue> {
    path.iter().try_fold(value, |current, token| match (token, current) {
        (PathToken::Index(i), NifValue::Array(items)) => items.get(*i),
        (PathToken::Key(k), NifValue::Struct(fields)) => fields.get(k),
        _ => None,
    })
}

fn nested_set(value: &mut NifValue, path: &[PathToken], new_value: NifValue) -> bool {
    let Some((first, rest)) = path.split_first() else {
        return false;
    };
    if rest.is_empty() {
        return match (first, value) {
            (PathToken::Index(i), NifValue::Array(items)) if *i < items.len() => {
                items[*i] = new_value;
                true
            }
            (PathToken::Key(k), NifValue::Struct(fields)) => {
                fields.insert(k.clone(), new_value);
                true
            }
            _ => false,
        };
    }
    let child = match (first, value) {
        (PathToken::Index(i), NifValue::Array(items)) => items.get_mut(*i),
        (PathToken::Key(k), NifValue::Struct(fields)) => fields.get_mut(k),
        _ => None,
    };
    child.is_some_and(|child| nested_set(child, rest, new_value))
}

impl NifBlock {
    pub fn get_field_path(&self, name: &str) -> Option<NifValue> {
        if let Some(value) = self.get_field(name) {
            return Some(value.clone());
        }
        let (base, path) = split_field_path(name)?;
        nested_get(self.get_field(base)?, &path).cloned()
    }

    /// `set_field` that also writes into `Field[0].Key` style paths; an
    /// unresolvable path appends a new field named after the whole path.
    pub fn set_field_path(&mut self, name: &str, value: NifValue) {
        let existing = self.fields.contains_key(name)
            || self.fields.keys().any(|k| k.split(':').next() == Some(name));
        if !existing && let Some((base, path)) = split_field_path(name) {
            let key = self
                .fields
                .keys()
                .find(|k| k.split(':').next() == Some(base))
                .cloned();
            if let Some(slot) = key.and_then(|k| self.fields.get_mut(&k)) {
                let mut updated = slot.clone();
                if nested_set(&mut updated, &path, value.clone()) {
                    *slot = updated;
                    return;
                }
            }
        }
        self.set_field(name, value);
    }
}
