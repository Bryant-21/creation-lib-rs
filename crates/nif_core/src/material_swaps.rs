//! Alternate textures as FO4 material swaps, shared by the FNV/FO3 and Skyrim NIF stages. The record pass names an own and a
//! replacement BGSM per swapped shape and pairs them in an MSWP; the NIF stage puts the shape on its own BGSM and writes both.

use crate::model::{NifBlock, NifFile, NifValue};

/// One alternate texture (`MODS`/`MO2S`: a 3D name, a TXST and a 3D index) of a model. The shape gets its own material
/// `original`, so the swap cannot reach shapes sharing its source material; `replacement` is that material with the TXST's
/// textures. Material paths are relative to `Materials\`, textures to `Textures\`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct MaterialSwap {
    pub model: String,
    pub shape: String,
    pub original: String,
    pub replacement: String,
    pub diffuse: String,
    pub normal: String,
    #[serde(default)]
    pub smooth_spec: String,
    /// The shape's index among the source NIF's geometry; it picks the shape, `shape` only labels it.
    pub index: u32,
}

/// An alternate texture's shape in the converted NIF: the `rank`-th shape named `shape`. The converters drop some shapes, so
/// the source shape at the swap's index names it; matching by 3D name alone mis-targets names that repeat or differ in case.
pub struct SwapTarget<'a> {
    pub swap: &'a MaterialSwap,
    pub shape: String,
    pub rank: usize,
}

pub fn swap_targets<'a>(source: &NifFile, swaps: &'a [MaterialSwap]) -> Vec<SwapTarget<'a>> {
    swaps
        .iter()
        .filter_map(|swap| {
            let (shape, rank) = source_shape(source, swap.index)?;
            Some(SwapTarget { swap, shape, rank })
        })
        .collect()
}

/// The source shape at `index` among the geometry: its name without the `:<n>` suffix and its rank
/// among the shapes of that name, which find it again in a converted NIF ([`converted_shape`]).
pub fn source_shape(source: &NifFile, index: u32) -> Option<(String, usize)> {
    let geometry: Vec<&str> = source
        .blocks
        .iter()
        .filter(|block| block.type_name.ends_with("TriShape") || block.type_name.ends_with("TriStrips"))
        .map(shape_base_name)
        .collect();
    let index = index as usize;
    let shape = *geometry.get(index)?;
    Some((shape.to_string(), geometry[..index].iter().filter(|other| **other == shape).count()))
}

pub fn converted_shape(nif: &NifFile, shape: &str, rank: usize) -> Option<usize> {
    nif.blocks
        .iter()
        .filter(|block| block.type_name.ends_with("TriShape") && shape_base_name(block) == shape)
        .nth(rank)
        .map(|block| block.block_id)
}

pub fn target_shapes<'a>(nif: &NifFile, targets: &[SwapTarget<'a>]) -> Vec<(usize, &'a MaterialSwap)> {
    targets.iter().filter_map(|target| Some((converted_shape(nif, &target.shape, target.rank)?, target.swap))).collect()
}

/// The shader `shape_id` draws with once it is the shape's own: a shader block another shape uses
/// too gets a copy, or the swap would reach that shape. Shapes of one `original` keep sharing.
pub fn own_shader(nif: &mut NifFile, shape_id: usize, swap: &MaterialSwap, targets: &[(usize, &MaterialSwap)]) -> Option<usize> {
    let shader_id = shader_of(&nif.blocks[shape_id])?;
    let shared = nif.blocks.iter().any(|block| {
        block.block_id != shape_id
            && shader_of(block) == Some(shader_id)
            && !targets.iter().any(|(other, other_swap)| *other == block.block_id && other_swap.original == swap.original)
    });
    if !shared {
        return Some(shader_id);
    }
    let mut copy = nif.blocks[shader_id].clone();
    let copy_id = nif.add_block(copy.type_name.clone(), None);
    copy.block_id = copy_id;
    nif.blocks[copy_id] = copy;
    nif.blocks[shape_id].set_field("Shader Property", NifValue::Ref(copy_id as i32));
    Some(copy_id)
}

/// A shape's name without the `:<n>` suffix exporters add to repeated names.
pub fn shape_base_name(block: &NifBlock) -> &str {
    let Some(NifValue::String(name)) = block.get_field("Name") else { return "" };
    let name = name.trim_end_matches('\0');
    match name.rsplit_once(':') {
        Some((base, index)) if !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => name,
    }
}

pub fn shader_of(block: &NifBlock) -> Option<usize> {
    if !block.type_name.ends_with("TriShape") {
        return None;
    }
    block.get_field("Shader Property").map(NifValue::as_i64).filter(|id| *id >= 0).map(|id| id as usize)
}
