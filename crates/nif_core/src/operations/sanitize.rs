use std::collections::{HashMap, HashSet};

use super::access::{array, field_num, ref_id};
use super::mesh::target_shapes;
use super::OperationResult;
use crate::model::{NifFile, NifValue};
use crate::schema::SCHEMA;

/// Set top-level Ref/Ptr values that point past the last block to -1.
pub fn sanitize_links(nif: &mut NifFile) -> OperationResult {
    let num_blocks = nif.blocks.len() as i64;
    let mut fixed = 0;
    for block in &mut nif.blocks {
        let mut ref_fields: HashMap<String, bool> = HashMap::new();
        for fdef in SCHEMA.get_all_fields(&block.type_name) {
            let is_ref = matches!(fdef.type_name, "Ref" | "Ptr");
            if let Some(suffix) = fdef.suffix {
                ref_fields.insert(format!("{}:{}", fdef.name, suffix), is_ref);
            }
            ref_fields.insert(fdef.name.to_string(), is_ref);
        }
        for (name, value) in block.fields.iter_mut() {
            if !ref_fields.get(name.as_str()).copied().unwrap_or(false) {
                continue;
            }
            let id = match value {
                NifValue::Ref(v) => *v as i64,
                NifValue::Int(v) => *v,
                NifValue::UInt(v) => *v as i64,
                _ => continue,
            };
            if id >= num_blocks {
                *value = NifValue::Ref(-1);
                fixed += 1;
            }
        }
    }
    OperationResult::ok(format!("Sanitized {fixed} invalid link(s)"), vec![])
}

/// Remove empty NiNodes (no children, no extra data); block 0 is kept.
pub fn remove_bogus_nodes(nif: &mut NifFile) -> OperationResult {
    let mut to_remove = Vec::new();
    for block in &nif.blocks {
        if block.block_id == 0 || !SCHEMA.is_subtype_of(&block.type_name, "NiNode") {
            continue;
        }
        let has_valid = |name: &str| array(block.get_field(name)).iter().any(|r| ref_id(r) >= 0);
        if !has_valid("Children") && !has_valid("Extra Data List") {
            to_remove.push(block.block_id);
        }
    }
    if !to_remove.is_empty() {
        nif.remove_blocks(&to_remove);
    }
    OperationResult::ok(format!("Removed {} empty node(s)", to_remove.len()), to_remove)
}

/// Depth-first, parents-before-children block order from block 0.
pub fn reorder_blocks(nif: &mut NifFile) -> OperationResult {
    if nif.blocks.is_empty() {
        return OperationResult::ok("No blocks to reorder", vec![]);
    }
    let count = nif.blocks.len();
    let schema = &*SCHEMA;
    let mut visited_set = HashSet::new();
    let mut visited = Vec::with_capacity(count);

    let mut visit = |start: usize, nif: &NifFile| {
        let mut stack: Vec<(usize, Vec<i32>, usize)> = Vec::new();
        if !visited_set.insert(start) {
            return;
        }
        visited.push(start);
        stack.push((start, nif.blocks[start].get_refs(schema), 0));
        while let Some((_, refs, next)) = stack.last_mut() {
            if *next >= refs.len() {
                stack.pop();
                continue;
            }
            let r = refs[*next];
            *next += 1;
            if r < 0 || r as usize >= count || !visited_set.insert(r as usize) {
                continue;
            }
            visited.push(r as usize);
            stack.push((r as usize, nif.blocks[r as usize].get_refs(schema), 0));
        }
    };
    visit(0, nif);
    for i in 0..count {
        visit(i, nif);
    }

    if visited.iter().copied().eq(0..count) {
        return OperationResult::ok("Blocks already in correct order", vec![]);
    }

    let old_to_new: HashMap<i32, i32> = visited
        .iter()
        .enumerate()
        .map(|(new, old)| (*old as i32, new as i32))
        .collect();
    let mut old_blocks: Vec<Option<_>> = std::mem::take(&mut nif.blocks).into_iter().map(Some).collect();
    nif.blocks = visited
        .iter()
        .enumerate()
        .map(|(new_id, old_id)| {
            let mut block = old_blocks[*old_id].take().expect("each block visited once");
            block.block_id = new_id;
            block
        })
        .collect();
    nif.remap_refs(&old_to_new);

    nif.header.num_blocks = count as u32;
    if !nif.header.block_type_index.is_empty() {
        nif.header.block_type_index = visited
            .iter()
            .filter_map(|old| nif.header.block_type_index.get(*old).copied())
            .collect();
    }
    if !nif.header.block_sizes.is_empty() {
        nif.header.block_sizes = visited
            .iter()
            .filter(|old| **old < nif.header.block_sizes.len())
            .map(|old| nif.header.block_sizes[*old])
            .collect();
    }
    OperationResult::ok(format!("Reordered {count} blocks"), vec![])
}

pub fn fix_invalid_names(nif: &mut NifFile) -> OperationResult {
    let mut modified = Vec::new();
    for block in &mut nif.blocks {
        let usable = match block.get_field("Name") {
            None | Some(NifValue::Null) => continue,
            Some(NifValue::String(s)) | Some(NifValue::Char(s)) => !s.trim().is_empty(),
            Some(_) => false,
        };
        if !usable {
            let name = format!("{}_{}", block.type_name, block.block_id);
            block.set_field("Name", NifValue::String(name));
            modified.push(block.block_id);
        }
    }
    OperationResult::ok(format!("Fixed {} invalid name(s)", modified.len()), modified)
}

/// Controller refs pointing past the block list become -1.
pub fn fill_blank_controllers(nif: &mut NifFile) -> OperationResult {
    let num_blocks = nif.blocks.len() as i32;
    let mut modified = Vec::new();
    for block in &mut nif.blocks {
        let Some(controller) = block.get_field("Controller") else {
            continue;
        };
        if ref_id(controller) >= num_blocks {
            block.set_field("Controller", NifValue::Ref(-1));
            modified.push(block.block_id);
        }
    }
    OperationResult::ok(
        format!("Fixed {} blank controller(s)", modified.len()),
        modified,
    )
}

pub fn sort_key_groups(nif: &mut NifFile, block_id: Option<usize>) -> OperationResult {
    let targets = match block_id {
        Some(id) => target_shapes(nif, Some(id)),
        None => nif.find_blocks("NiKeyframeData"),
    };
    let mut modified = Vec::new();
    for id in targets {
        let mut changed = false;
        for group in ["Translations", "Rotations", "Scales", "XYZ Rotations", "Quaternion Keys"] {
            let Some(NifValue::Array(keys)) = nif.blocks[id].get_field_mut(group) else {
                continue;
            };
            if keys.len() < 2 {
                continue;
            }
            let time = |key: &NifValue| {
                field_num(key, "Time")
                    .or_else(|| field_num(key, "time"))
                    .unwrap_or(0.0)
            };
            if keys.windows(2).any(|w| time(&w[0]) > time(&w[1])) {
                keys.sort_by(|a, b| time(a).total_cmp(&time(b)));
                changed = true;
            }
        }
        if changed {
            modified.push(id);
        }
    }
    OperationResult::ok(
        format!("Sorted key groups on {} block(s)", modified.len()),
        modified,
    )
}

pub fn sanitize_all(nif: &mut NifFile) -> OperationResult {
    let results = [
        sanitize_links(nif),
        remove_bogus_nodes(nif),
        fix_invalid_names(nif),
        fill_blank_controllers(nif),
        reorder_blocks(nif),
    ];
    let mut modified: Vec<usize> = Vec::new();
    for result in &results {
        for id in &result.modified_block_ids {
            if !modified.contains(id) {
                modified.push(*id);
            }
        }
    }
    let description = results
        .iter()
        .map(|r| r.description.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    let warnings = results.iter().flat_map(|r| r.warnings.clone()).collect();
    OperationResult::ok(format!("Sanitize all: {description}"), modified).with_warnings(warnings)
}
