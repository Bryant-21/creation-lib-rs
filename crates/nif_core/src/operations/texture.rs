use super::access::array;
use crate::model::{NifFile, NifValue};

/// Texture paths referenced by `BSShaderTextureSet` blocks, de-duplicated
/// case-insensitively in first-seen order.
pub fn extract_texture_paths(nif: &NifFile) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut unique = Vec::new();
    for block in nif.blocks.iter().filter(|b| b.type_name == "BSShaderTextureSet") {
        for texture in array(block.get_field("Textures")) {
            let (NifValue::String(path) | NifValue::Char(path)) = texture else {
                continue;
            };
            let path = path.trim();
            if !path.is_empty() && seen.insert(path.to_lowercase()) {
                unique.push(path.to_string());
            }
        }
    }
    unique
}
