//! Reads a finished FO4 model back and reports what crashes or hangs the game. FO4 reads a NIF's blocks back to back by its
//! own field list and does not use the header's block sizes: a block with a field too few or too many shifts everything after
//! it, and the game crashes on the next string or reference.

use std::collections::{BTreeMap, HashSet};

use crate::io::{NifReader, ReadError, reader::NifReadOptions, writer::fill_absent_fields};
use crate::model::{NifBlock, NifFile, NifHeader, NifValue};
use crate::schema::SCHEMA;

/// What would crash or hang FO4 when it loads, animates or draws this finished FO4 NIF, one line per fault. FO4's own models
/// have none.
pub fn faults(bytes: &[u8]) -> Result<Vec<String>, ReadError> {
    let mut nif = NifReader::read_with_options(bytes, &SCHEMA, NifReadOptions::raw_arrays_lean())?;
    let NifFile { header, blocks, .. } = &mut nif;
    let mut faults = Vec::new();
    let mut shader_users = BTreeMap::<i64, usize>::new();
    for block in blocks {
        // A lightning controller also points at the shader of the shape it drives.
        if SCHEMA.is_subtype_of(&block.type_name, "NiAVObject")
            && let Some(shader) = block.get_field("Shader Property").map(NifValue::as_i64).filter(|id| *id >= 0)
        {
            *shader_users.entry(shader).or_default() += 1;
        }
        if let Some(NifValue::Array(extra)) = block.get_field("Extra Data List")
            && extra.iter().any(|id| id.as_i64() < 0)
        {
            faults.push(format!("{} has an empty extra data entry (block {})", block.type_name, block.block_id));
        }
        let nameless = nameless_entries(block);
        if nameless > 0 {
            faults.push(format!("NiControllerSequence has animation entries that name no node (block {}, {nameless} entries)", block.block_id));
        }
        faults.extend(size_fault(block, header));
    }
    let shared = shader_users.iter().filter(|(_, users)| **users > 1);
    faults.extend(shared.map(|(shader, users)| format!("shapes share one shader block (block {shader}, {users} shapes)")));
    faults.extend(freed_bones(&nif));
    Ok(faults)
}

fn size_fault(block: &mut NifBlock, header: &NifHeader) -> Option<String> {
    let (id, extra) = (block.block_id, block.remainder.len());
    if block.fields.is_empty() && extra > 0 {
        return Some(format!("{} has no known field list (block {id}, {extra} bytes)", block.type_name));
    }
    if let Some(first) = fill_absent_fields(block, header, &SCHEMA).first() {
        return Some(format!("{} ends before {first} (block {id})", block.type_name));
    }
    (extra > 0).then(|| format!("{} is too long (block {id}, by {extra} bytes)", block.type_name))
}

/// A skin points at its bones without holding them. FO4 frees a node that hangs under no root once the file is read, and the
/// nodes it lists with it.
fn freed_bones(nif: &NifFile) -> Vec<String> {
    let ids = |block: &NifBlock, field: &str| match block.get_field(field) {
        Some(NifValue::Array(ids)) => ids.iter().filter_map(|id| usize::try_from(id.as_i64()).ok()).collect(),
        _ => Vec::new(),
    };
    let mut held = HashSet::new();
    let mut pending: Vec<usize> = nif.header.footer_roots.iter().filter_map(|id| usize::try_from(*id).ok()).collect();
    while let Some(id) = pending.pop() {
        if let Some(block) = nif.blocks.get(id)
            && held.insert(id)
        {
            pending.extend(ids(block, "Children"));
        }
    }
    let taken: HashSet<usize> = nif.blocks.iter().filter(|block| !held.contains(&block.block_id)).flat_map(|block| ids(block, "Children")).collect();
    nif.blocks
        .iter()
        .filter(|block| block.type_name == "BSSkin::Instance")
        .filter_map(|skin| {
            let freed = ids(skin, "Bones").into_iter().filter(|bone| !held.contains(bone) || taken.contains(bone)).count();
            (freed > 0).then(|| format!("a skin uses bones the game frees after loading (block {}, {freed} bones)", skin.block_id))
        })
        .collect()
}

fn nameless_entries(block: &NifBlock) -> usize {
    let Some(NifValue::Array(entries)) = block.get_field("Controlled Blocks") else { return 0 };
    let named = |entry: &&NifValue| {
        // FO4's own models have entries with an empty name; the crash is on no string at all.
        matches!(entry, NifValue::Struct(fields) if matches!(fields.get("Node Name"), Some(NifValue::String(_))))
    };
    entries.len() - entries.iter().filter(named).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;

    fn sequence(node: NifValue) -> IndexMap<String, NifValue> {
        let entry = IndexMap::from([("Node Name".to_string(), node)]);
        IndexMap::from([
            ("Num Controlled Blocks".to_string(), NifValue::UInt(1)),
            ("Controlled Blocks".to_string(), NifValue::Array(vec![NifValue::Struct(entry)])),
        ])
    }

    #[test]
    fn blocks_fo4_cannot_load_or_draw_are_faults_and_a_sound_file_has_none() {
        let mut nif = NifFile::new("fo4");
        let modifier = nif.add_block("NiPSysGravityModifier", None);
        nif.add_block("NiControllerSequence", Some(sequence(NifValue::String(String::new()))));
        assert_eq!(faults(&nif.to_bytes().unwrap()).unwrap(), Vec::<String>::new());

        let mut short = nif.clone();
        short.blocks[modifier].fields.shift_remove("World Aligned");
        assert_eq!(faults(&short.to_bytes().unwrap()).unwrap(), [format!("NiPSysGravityModifier ends before World Aligned (block {modifier})")]);

        let mut long = nif.clone();
        long.blocks[modifier].remainder = vec![0; 3];
        assert_eq!(faults(&long.to_bytes().unwrap()).unwrap(), [format!("NiPSysGravityModifier is too long (block {modifier}, by 3 bytes)")]);

        let mut empty = nif.clone();
        empty.blocks[0].set_field("Num Extra Data List", NifValue::UInt(1));
        empty.blocks[0].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(-1)]));
        assert_eq!(faults(&empty.to_bytes().unwrap()).unwrap(), ["BSFadeNode has an empty extra data entry (block 0)"]);
        let extra = empty.add_block("NiStringExtraData", None);
        empty.blocks[0].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(extra as i32)]));
        empty.remove_blocks(&[extra]);
        assert_eq!(faults(&empty.to_bytes().unwrap()).unwrap(), Vec::<String>::new());

        let mut shared = nif.clone();
        let shader = shared.add_block("BSLightingShaderProperty", None);
        for _ in 0..2 {
            let shape = shared.add_block("BSTriShape", None);
            shared.blocks[shape].set_field("Shader Property", NifValue::Ref(shader as i32));
        }
        assert_eq!(faults(&shared.to_bytes().unwrap()).unwrap(), [format!("shapes share one shader block (block {shader}, 2 shapes)")]);

        let nameless = nif.add_block("NiControllerSequence", Some(sequence(NifValue::Null)));
        assert_eq!(
            faults(&nif.to_bytes().unwrap()).unwrap(),
            [format!("NiControllerSequence has animation entries that name no node (block {nameless}, 1 entries)")]
        );
    }
}
