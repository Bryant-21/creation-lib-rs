use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;

use crate::model::{NifBlock, NifFile, NifValue, bare_name as bare, remap_block_refs};
use crate::schema::{FieldDef, NifSchema, SCHEMA};

const BACK_REF_FIELDS: [&str; 6] = [
    "Target",
    "Manager",
    "Scene",
    "Extra Targets",
    "Affected Nodes",
    "Affected Node Pointers",
];

fn is_ref(fdef: &FieldDef) -> bool {
    matches!(fdef.type_name, "Ref" | "Ptr") || matches!(fdef.template, Some("Ref" | "Ptr"))
}

fn collect_scalar_refs(value: &NifValue, out: &mut Vec<i32>) {
    let one = |v: &NifValue| match v {
        NifValue::Ref(r) if *r >= 0 => Some(*r),
        NifValue::Int(i) if *i >= 0 => Some(*i as i32),
        NifValue::UInt(u) => Some(*u as i32),
        _ => None,
    };
    match value {
        NifValue::Array(items) => out.extend(items.iter().filter_map(one)),
        other => out.extend(one(other)),
    }
}

fn collect(value: &NifValue, fdef: &FieldDef, schema: &NifSchema, out: &mut Vec<i32>) {
    if is_ref(fdef) {
        collect_scalar_refs(value, out);
        return;
    }
    match value {
        NifValue::Struct(fields) => walk_struct(fields, fdef.type_name, schema, out),
        NifValue::Array(items) => {
            for item in items {
                if let NifValue::Struct(fields) = item {
                    walk_struct(fields, fdef.type_name, schema, out);
                }
            }
        }
        _ => {}
    }
}

fn walk_struct(
    fields: &IndexMap<String, NifValue>,
    struct_type: &str,
    schema: &NifSchema,
    out: &mut Vec<i32>,
) {
    let Some(definition) = schema.get_struct(struct_type) else {
        return;
    };
    for (key, value) in fields {
        if BACK_REF_FIELDS.contains(&bare(key)) {
            continue;
        }
        if let Some(sfdef) = definition.fields.iter().find(|f| f.name == bare(key)) {
            collect(value, sfdef, schema, out);
        }
    }
}

/// Ref/Ptr targets that are true dependencies (not upward or sideways links).
pub fn forward_refs(block: &NifBlock, schema: &NifSchema) -> Vec<i32> {
    if block.type_name == "NiDefaultAVObjectPalette" {
        return Vec::new();
    }
    let all_fields = schema.get_all_fields(&block.type_name);
    let mut refs = Vec::new();
    for (name, value) in &block.fields {
        if BACK_REF_FIELDS.contains(&bare(name)) {
            continue;
        }
        if let Some(fdef) = all_fields.iter().find(|f| f.name == bare(name)) {
            collect(value, fdef, schema, &mut refs);
        }
    }
    refs
}

pub fn collect_dependency_tree(nif: &NifFile, block_ids: &[usize]) -> Vec<usize> {
    fn walk(nif: &NifFile, id: usize, visited: &mut HashSet<usize>, order: &mut Vec<usize>) {
        if id >= nif.blocks.len() || !visited.insert(id) {
            return;
        }
        for r in forward_refs(&nif.blocks[id], &SCHEMA) {
            if r >= 0 {
                walk(nif, r as usize, visited, order);
            }
        }
        order.push(id);
    }
    let mut visited = HashSet::new();
    let mut order = Vec::new();
    for id in block_ids {
        walk(nif, *id, &mut visited, &mut order);
    }
    order
}

/// Copy blocks and their forward dependencies from `source` into `target`;
/// returns the source-to-target block id map.
pub fn copy_blocks(
    source: &NifFile,
    block_ids: &[usize],
    target: &mut NifFile,
    attach_to: Option<usize>,
) -> HashMap<usize, usize> {
    let dependencies = collect_dependency_tree(source, block_ids);
    let mut id_map = HashMap::new();
    let mut ref_map = HashMap::new();
    for (next_id, &src_id) in (target.blocks.len()..).zip(&dependencies) {
        id_map.insert(src_id, next_id);
        ref_map.insert(src_id as i32, next_id as i32);
    }
    for &src_id in &dependencies {
        let mut block = source.blocks[src_id].clone();
        remap_block_refs(&mut block, &ref_map, &SCHEMA);
        target.register_block(block);
    }

    if let Some(parent_id) = attach_to
        && let Some(parent) = target.blocks.get_mut(parent_id)
    {
        for src_id in block_ids {
            let Some(&new_id) = id_map.get(src_id) else {
                continue;
            };
            if let Some(NifValue::Array(children)) = parent.get_field_mut("Children") {
                children.push(NifValue::Ref(new_id as i32));
            }
            if let Some(count) = parent.get_field_mut("Num Children")
                && let NifValue::Int(_) | NifValue::UInt(_) = count
            {
                *count = NifValue::UInt(count.as_usize() as u64 + 1);
            }
        }
    }
    id_map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copying_a_look_at_interpolator_brings_and_repoints_its_colon_named_refs() {
        const FIELDS: [&str; 3] = ["Interpolator: Translation", "Interpolator: Roll", "Interpolator: Scale"];
        let mut source = NifFile::default();
        let look_at = source.add_block("NiLookAtInterpolator", None);
        let targets = [
            source.add_block("NiPoint3Interpolator", None),
            source.add_block("NiFloatInterpolator", None),
            source.add_block("NiFloatInterpolator", None),
        ];
        for (field, target) in FIELDS.into_iter().zip(targets) {
            source.blocks[look_at].fields.insert(field.to_string(), NifValue::Ref(target as i32));
        }
        let mut target = NifFile::default();
        target.add_block("NiNode", None);

        let id_map = copy_blocks(&source, &[look_at], &mut target, None);

        assert_eq!(target.blocks.len(), 5, "the three sub-interpolators come along");
        let copied = &target.blocks[id_map[&look_at]];
        for (field, source_target) in FIELDS.into_iter().zip(targets) {
            let expected = id_map[&source_target] as i32;
            assert_eq!(copied.fields.get(field), Some(&NifValue::Ref(expected)), "{field}");
        }
    }
}
