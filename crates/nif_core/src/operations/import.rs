//! Kitbash import: copy the chosen categories of a source root's children under the target root.

use super::access::ref_list;
use super::actions::SnapshotAction;
use super::copy::copy_blocks;
use super::sanitize::sanitize_links;
use crate::model::NifFile;
use crate::schema::SCHEMA;

const ANIMATION_TYPES: [&str; 3] = ["NiControllerManager", "NiControllerSequence", "NiMultiTargetTransformController"];
const CONNECT_POINT_TYPES: [&str; 2] = ["BSConnectPoint::Parents", "BSConnectPoint::Children"];
const ROOT_EXTRA_DATA_TYPES: [&str; 3] = ["BSXFlags", "BSBehaviorGraphExtraData", "NiDefaultAVObjectPalette"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportOptions {
    pub import_geometry: bool,
    pub import_animations: bool,
    pub import_connect_points: bool,
    pub import_root_extra_data: bool,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self { import_geometry: true, import_animations: true, import_connect_points: true, import_root_extra_data: true }
    }
}

#[derive(Default)]
pub struct ImportResult {
    pub imported_count: usize,
    pub skipped: Vec<String>,
    pub error: String,
    /// Already applied; the caller pushes it on its undo stack. `None` when nothing was copied.
    pub action: Option<SnapshotAction>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ChildCategories {
    pub geometry: Vec<usize>,
    pub animations: Vec<usize>,
    pub connect_points: Vec<usize>,
    pub root_extra_data: Vec<usize>,
}

fn valid_children(nif: &NifFile, block_id: usize, field: &str) -> Vec<usize> {
    let Some(block) = nif.get_block(block_id) else { return Vec::new() };
    ref_list(block.get_field(field))
        .into_iter()
        .filter(|&r| r >= 0 && (r as usize) < nif.blocks.len())
        .map(|r| r as usize)
        .collect()
}

pub fn categorize_children(nif: &NifFile, root_block_id: usize) -> ChildCategories {
    let mut out = ChildCategories::default();
    for bid in valid_children(nif, root_block_id, "Children") {
        let type_name = nif.blocks[bid].type_name.as_str();
        let bucket = if ANIMATION_TYPES.contains(&type_name) {
            &mut out.animations
        } else if CONNECT_POINT_TYPES.contains(&type_name) {
            &mut out.connect_points
        } else if ROOT_EXTRA_DATA_TYPES.contains(&type_name) {
            &mut out.root_extra_data
        } else {
            &mut out.geometry
        };
        bucket.push(bid);
    }
    out
}

fn existing_root_extra_types(nif: &NifFile) -> Vec<&str> {
    ["Extra Data List", "Children"]
        .iter()
        .flat_map(|field| valid_children(nif, 0, field))
        .map(|bid| nif.blocks[bid].type_name.as_str())
        .filter(|t| ROOT_EXTRA_DATA_TYPES.contains(t))
        .collect()
}

pub fn import_nif(target: &mut NifFile, source: &NifFile, options: ImportOptions) -> ImportResult {
    if source.blocks.is_empty() {
        return ImportResult { error: "Source NIF has no blocks".into(), ..Default::default() };
    }
    if !SCHEMA.is_subtype_of(&source.blocks[0].type_name, "NiNode") {
        return ImportResult {
            error: "Source NIF root (block 0) is not an NiNode subtype".into(),
            ..Default::default()
        };
    }
    let categories = categorize_children(source, 0);
    let mut selected = Vec::new();
    let mut skipped = Vec::new();
    if options.import_geometry {
        selected.extend(&categories.geometry);
    }
    if options.import_animations {
        selected.extend(&categories.animations);
    }
    if options.import_connect_points {
        selected.extend(&categories.connect_points);
    }
    if options.import_root_extra_data {
        let existing = existing_root_extra_types(target);
        for &bid in &categories.root_extra_data {
            let type_name = &source.blocks[bid].type_name;
            if existing.contains(&type_name.as_str()) {
                skipped.push(format!("Skipped {type_name} (already exists on target root)"));
            } else {
                selected.push(bid);
            }
        }
    }
    if selected.is_empty() {
        return ImportResult { skipped, ..Default::default() };
    }

    let mut action = SnapshotAction::new("Import NIF");
    action.capture_before(target);
    let before = target.blocks.len();
    copy_blocks(source, &selected, target, Some(0));
    let imported_count = target.blocks.len() - before;
    sanitize_links(target);
    action.capture_after(target);
    ImportResult { imported_count, skipped, error: String::new(), action: Some(action) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NifValue;
    use crate::operations::actions::NifAction;

    fn nif_with(children: &[&str]) -> NifFile {
        let mut nif = NifFile::new("fo4");
        let mut refs = Vec::new();
        for t in children {
            refs.push(NifValue::Ref(nif.add_block(*t, None) as i32));
        }
        let n = refs.len();
        let root = &mut nif.blocks[0];
        root.set_field("Children", NifValue::Array(refs));
        root.set_field("Num Children", NifValue::UInt(n as u64));
        nif
    }

    #[test]
    fn imports_selected_and_skips_existing_extra_data() {
        let source = nif_with(&["BSTriShape", "BSXFlags"]);
        let mut target = nif_with(&["BSXFlags"]);
        let mut result = import_nif(&mut target, &source, ImportOptions::default());
        assert_eq!(result.imported_count, 1);
        assert_eq!(result.skipped, ["Skipped BSXFlags (already exists on target root)"]);
        assert_eq!(ref_list(target.blocks[0].get_field("Children")), [1, 2]);
        assert_eq!(target.blocks[2].type_name, "BSTriShape");
        result.action.as_mut().unwrap().undo(&mut target);
        assert_eq!(target.blocks.len(), 2);
    }

    #[test]
    fn nothing_selected_and_bad_root() {
        let source = nif_with(&["BSTriShape"]);
        let mut target = nif_with(&[]);
        let none = ImportOptions { import_geometry: false, ..Default::default() };
        let result = import_nif(&mut target, &source, none);
        assert_eq!(result.imported_count, 0);
        assert!(result.action.is_none());
        let mut bad = NifFile::new("fo4");
        bad.blocks[0].type_name = "BSTriShape".into();
        assert!(import_nif(&mut target, &bad, ImportOptions::default()).error.contains("NiNode"));
    }
}
