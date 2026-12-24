use std::borrow::Cow;

use once_cell::sync::Lazy;
use rustc_hash::{FxHashMap, FxHashSet};

use super::generated::*;
use super::types::*;

/// Every relationship the readers and writers ask for is a pure function of the generated schema, so it is all
/// built once here and shared read-only: NIF workers never lock or allocate to look a type up.
struct SchemaTables {
    basics: FxHashMap<&'static str, &'static BasicTypeDef>,
    enums: FxHashMap<&'static str, &'static EnumTypeDef>,
    bitflags: FxHashMap<&'static str, &'static BitflagTypeDef>,
    bitfields: FxHashMap<&'static str, &'static BitfieldTypeDef>,
    structs: FxHashMap<&'static str, &'static StructTypeDef>,
    niobjects: FxHashMap<&'static str, &'static NiObjectTypeDef>,
    hierarchy: FxHashMap<&'static str, Vec<&'static str>>,
    all_fields: FxHashMap<&'static str, Vec<&'static FieldDef>>,
    field_plans: FxHashMap<&'static str, Vec<FieldPlanEntry>>,
    /// Per type, each field by its bare name and by the `name:suffix` key the reader gives disambiguated fields,
    /// the later field winning a key two share.
    field_defs_by_key: FxHashMap<&'static str, FxHashMap<Cow<'static, str>, &'static FieldDef>>,
    /// Per struct, each of its own fields by bare name, the later field winning a name two share.
    struct_fields_by_name: FxHashMap<&'static str, FxHashMap<&'static str, &'static FieldDef>>,
    /// Structs with a Ref/Ptr field, directly or through a struct-typed field. A walk for refs can skip the rest.
    structs_with_refs: FxHashSet<&'static str>,
}

static TABLES: Lazy<SchemaTables> = Lazy::new(SchemaTables::build);

impl SchemaTables {
    fn build() -> Self {
        fn by_name<T, F: Fn(&'static T) -> &'static str>(items: &'static [T], name: F) -> FxHashMap<&'static str, &'static T> {
            items.iter().map(|item| (name(item), item)).collect()
        }
        let mut tables = Self {
            basics: by_name(BASIC_TYPES, |t| t.name),
            enums: by_name(ENUM_TYPES, |t| t.name),
            bitflags: by_name(BITFLAG_TYPES, |t| t.name),
            bitfields: by_name(BITFIELD_TYPES, |t| t.name),
            structs: by_name(STRUCT_TYPES, |t| t.name),
            niobjects: by_name(NIOBJECT_TYPES, |t| t.name),
            hierarchy: FxHashMap::default(),
            all_fields: FxHashMap::default(),
            field_plans: FxHashMap::default(),
            field_defs_by_key: FxHashMap::default(),
            struct_fields_by_name: FxHashMap::default(),
            structs_with_refs: FxHashSet::default(),
        };
        let names: Vec<&'static str> = tables.niobjects.keys().chain(tables.structs.keys()).copied().collect();
        for name in names {
            let chain = tables.chain(name);
            tables.hierarchy.insert(name, chain);
            let fields = tables.collect_fields(name);
            let plan = fields
                .iter()
                .map(|&fdef| FieldPlanEntry {
                    fdef,
                    key: match fdef.suffix {
                        Some(sfx) => format!("{}:{}", fdef.name, sfx),
                        None => fdef.name.to_string(),
                    },
                })
                .collect();
            let mut by_key: FxHashMap<Cow<'static, str>, &'static FieldDef> =
                FxHashMap::with_capacity_and_hasher(fields.len(), Default::default());
            for &fdef in &fields {
                by_key.insert(Cow::Borrowed(fdef.name), fdef);
                if let Some(sfx) = fdef.suffix {
                    by_key.insert(Cow::Owned(format!("{}:{}", fdef.name, sfx)), fdef);
                }
            }
            tables.all_fields.insert(name, fields);
            tables.field_plans.insert(name, plan);
            tables.field_defs_by_key.insert(name, by_key);
        }
        for s in STRUCT_TYPES {
            let by_name = s.fields.iter().map(|fdef| (fdef.name, fdef)).collect();
            tables.struct_fields_by_name.insert(s.name, by_name);
        }
        tables.structs_with_refs = tables.find_structs_with_refs();
        tables
    }

    fn find_structs_with_refs(&self) -> FxHashSet<&'static str> {
        let is_ref = |f: &FieldDef| {
            matches!(f.type_name, "Ref" | "Ptr") || matches!(f.template, Some("Ref") | Some("Ptr"))
        };
        let mut with_refs = FxHashSet::default();
        loop {
            let before = with_refs.len();
            for (&name, s) in &self.structs {
                if !with_refs.contains(name)
                    && s.fields
                        .iter()
                        .any(|f| is_ref(f) || with_refs.contains(f.type_name))
                {
                    with_refs.insert(name);
                }
            }
            if with_refs.len() == before {
                return with_refs;
            }
        }
    }

    fn chain(&self, type_name: &'static str) -> Vec<&'static str> {
        let mut chain = Vec::new();
        let mut current = Some(type_name);
        while let Some(cur) = current {
            if chain.contains(&cur) {
                break;
            }
            chain.push(cur);
            current = self.niobjects.get(cur).and_then(|n| n.parent);
        }
        chain
    }

    fn collect_fields(&self, type_name: &str) -> Vec<&'static FieldDef> {
        if let Some(obj) = self.niobjects.get(type_name) {
            let mut fields = obj.parent.map(|parent| self.collect_fields(parent)).unwrap_or_default();
            fields.extend(obj.fields.iter());
            fields
        } else if let Some(s) = self.structs.get(type_name) {
            s.fields.iter().collect()
        } else {
            Vec::new()
        }
    }
}

pub struct NifSchema {
    tables: &'static SchemaTables,
}

#[derive(Debug, Clone)]
pub struct FieldPlanEntry {
    pub fdef: &'static FieldDef,
    pub key: String,
}

impl NifSchema {
    /// Cheap: every instance shares the one set of tables built on first use.
    pub fn from_generated() -> Self {
        Self { tables: &TABLES }
    }

    pub fn get_basic(&self, name: &str) -> Option<&BasicTypeDef> {
        self.tables.basics.get(name).copied()
    }
    pub fn get_enum(&self, name: &str) -> Option<&EnumTypeDef> {
        self.tables.enums.get(name).copied()
    }
    pub fn get_bitflag(&self, name: &str) -> Option<&BitflagTypeDef> {
        self.tables.bitflags.get(name).copied()
    }
    pub fn get_bitfield(&self, name: &str) -> Option<&BitfieldTypeDef> {
        self.tables.bitfields.get(name).copied()
    }
    pub fn get_struct(&self, name: &str) -> Option<&StructTypeDef> {
        self.tables.structs.get(name).copied()
    }
    pub fn get_niobject(&self, name: &str) -> Option<&NiObjectTypeDef> {
        self.tables.niobjects.get(name).copied()
    }

    pub fn is_known_type(&self, name: &str) -> bool {
        let t = self.tables;
        t.basics.contains_key(name)
            || t.enums.contains_key(name)
            || t.bitflags.contains_key(name)
            || t.bitfields.contains_key(name)
            || t.structs.contains_key(name)
            || t.niobjects.contains_key(name)
    }

    pub fn get_type_hierarchy(&self, type_name: &str) -> Vec<String> {
        match self.tables.hierarchy.get(type_name) {
            Some(chain) => chain.iter().map(|s| s.to_string()).collect(),
            None => vec![type_name.to_string()],
        }
    }

    pub fn is_subtype_of(&self, type_name: &str, base: &str) -> bool {
        match self.tables.hierarchy.get(type_name) {
            Some(chain) => chain.iter().any(|&s| s == base),
            None => type_name == base,
        }
    }

    pub fn get_all_fields(&self, type_name: &str) -> &'static [&'static FieldDef] {
        self.tables.all_fields.get(type_name).map_or(&[], Vec::as_slice)
    }

    pub fn get_all_field_plan(&self, type_name: &str) -> &'static [FieldPlanEntry] {
        self.tables.field_plans.get(type_name).map_or(&[], Vec::as_slice)
    }

    /// The field of `type_name` (inherited included) stored under `key`: a bare field name or the `name:suffix` key the
    /// reader gives a disambiguated field. The later field wins when two share a key, matching the reader's insertion order.
    pub fn get_field_def_by_key(&self, type_name: &str, key: &str) -> Option<&'static FieldDef> {
        self.tables
            .field_defs_by_key
            .get(type_name)?
            .get(key)
            .copied()
    }

    /// Whether a value of struct type `name` can hold a block ref: false for unknown types and for structs with
    /// no Ref/Ptr field at any depth (vertex data, triangles, keys), so a ref walk need not visit them.
    pub fn struct_may_hold_refs(&self, name: &str) -> bool {
        self.tables.structs_with_refs.contains(name)
    }

    /// The field of struct `struct_name` whose bare name is `name`, the later one winning when two share it.
    pub fn get_struct_field_by_name(
        &self,
        struct_name: &str,
        name: &str,
    ) -> Option<&'static FieldDef> {
        self.tables
            .struct_fields_by_name
            .get(struct_name)?
            .get(name)
            .copied()
    }
}

pub static SCHEMA: Lazy<NifSchema> = Lazy::new(NifSchema::from_generated);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_key_tables_match_maps_built_per_call() {
        let s = NifSchema::from_generated();
        let mut checked = 0usize;
        let types: Vec<&'static str> = s
            .tables
            .niobjects
            .keys()
            .chain(s.tables.structs.keys())
            .copied()
            .collect();
        for type_name in types {
            let mut reference: std::collections::HashMap<String, &FieldDef> =
                std::collections::HashMap::new();
            for &fdef in s.get_all_fields(type_name) {
                reference.insert(fdef.name.to_string(), fdef);
                if let Some(sfx) = fdef.suffix {
                    reference.insert(format!("{}:{sfx}", fdef.name), fdef);
                }
            }
            for (key, &expected) in &reference {
                let got = s.get_field_def_by_key(type_name, key).expect("key present");
                assert!(std::ptr::eq(got, expected), "{type_name} {key}");
                checked += 1;
            }
            assert!(
                s.get_field_def_by_key(type_name, "\u{1}no such field")
                    .is_none()
            );
        }
        for st in STRUCT_TYPES {
            let sdef = s.get_struct(st.name).expect("struct");
            let reference: std::collections::HashMap<&str, &FieldDef> =
                sdef.fields.iter().map(|f| (f.name, f)).collect();
            for (name, &expected) in &reference {
                let got = s
                    .get_struct_field_by_name(st.name, name)
                    .expect("field present");
                assert!(std::ptr::eq(got, expected), "{} {name}", st.name);
                checked += 1;
            }
        }
        assert!(checked > 5_000, "checked {checked} keys");
    }

}
