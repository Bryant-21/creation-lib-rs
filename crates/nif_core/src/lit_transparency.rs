//! FO4's GBuffer pass gives a blended `BSLightingShaderProperty` no render passes unless it is a decal, so
//! the see-through lit shapes of older games become `BSEffectShaderProperty` + BGEM, as vanilla FO4 glass is.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use glam::Vec3;
use materials_native::base::BaseHeader;
use materials_native::bgem;
use materials_native::convert::select_cubemap_bgem;

use crate::convert_file::{apply_bgem_to_effect_shader, effect_shader_fields, remove_blocks};
use crate::model::{value_f64, NifBlock, NifFile, NifValue};
use crate::operations::access::{triangle_indices, vertex_positions};
use crate::skyrim::{linked_alpha_settings, lit_effect_material, lit_shape_has_holes, AlphaSettings};

const LIGHTING_SHADER: &str = "BSLightingShaderProperty";
const EFFECT_SHADER: &str = "BSEffectShaderProperty";
const LIT_COLOUR_CONTROLLER: &str = "BSLightingShaderPropertyColorController";
const EFFECT_COLOUR_CONTROLLER: &str = "BSEffectShaderPropertyColorController";
const TEXTURE_SET: &str = "BSShaderTextureSet";
const ALPHA_PROPERTY: &str = "NiAlphaProperty";

const ALPHA_BLEND_BIT: i64 = 1;
const ALPHA_TEST_BIT: i64 = 1 << 9;

const SLSF1_SKINNED: u64 = 1 << 1;
const SLSF1_VERTEX_ALPHA: u64 = 1 << 3;
const SLSF1_EXTERNAL_EMITTANCE: u64 = 1 << 29;
const SLSF2_VERTEX_COLORS: u64 = 1 << 5;
const SLSF2_TRANSFORM_CHANGED: u64 = 1 << 7;
const SLSF1_ANY_DECAL: u64 = (1 << 26) | (1 << 27);
const SLSF1_NOT_GLASS: u64 = (1 << 10) | (1 << 17) | (1 << 18) | (1 << 21) | (1 << 26) | (1 << 27);

const BLEND_ONE: u32 = 0;
const BLEND_SRC_ALPHA: u32 = 6;
const BLEND_INV_SRC_ALPHA: u32 = 7;
const OPAQUE_ALPHA: u8 = 250;
const EMPTY_ALPHA: u8 = 12;
/// Lies between a crib with plastic sides (75% opaque), better solid than black, and a helmet with a visor (71%).
const SOLID_SHARE: f64 = 0.73;
const SURFACE_POINTS: f32 = 16384.0;

/// Texture paths are relative to `textures/`.
pub struct LitEffectInput {
    pub diffuse: String,
    pub normal: String,
    pub env_mask: String,
    /// The source's own cubemap and scale; None takes the default glass reflection.
    pub env_map: Option<(String, f32)>,
    pub blend: (u32, u32),
    pub alpha: f32,
    pub two_sided: bool,
    pub tile_u: bool,
    pub tile_v: bool,
    /// `[u offset, v offset, u scale, v scale]`
    pub uv: [f32; 4],
    pub emission: Option<([f32; 3], f32)>,
}

/// The blend factors of a shape FO4's lit path cannot draw: blended without alpha test, and neither a decal
/// nor a face, eye or hair shader (hair and teeth keep their lit shading, opaque).
pub fn effect_blend(alpha_blend: Option<(u32, u32)>, alpha_test: bool, flags_1: u64) -> Option<(u32, u32)> {
    alpha_blend.filter(|_| !alpha_test && flags_1 & SLSF1_NOT_GLASS == 0)
}

/// A `BSLightingShaderProperty*Controller` drives lit-only members, so an animated shader cannot change type. The effect shader
/// does animate an emissive colour, but has no glow map to mask it, so only the blends that no opaque lit shape can stand in
/// for change: Rex's skull cap tints the brain behind it.
pub fn controllers_need_lit(nif: &NifFile, shader: &NifBlock, blend: (u32, u32)) -> bool {
    let controllers = controller_chain(nif, shader);
    !controllers.is_empty()
        && (blend == (BLEND_SRC_ALPHA, BLEND_INV_SRC_ALPHA) || !controllers.iter().all(|id| animates_emissive_colour(&nif.blocks[*id])))
}

pub fn has_animated_emissive_colour(nif: &NifFile, shader: &NifBlock) -> bool {
    controller_chain(nif, shader).iter().any(|id| animates_emissive_colour(&nif.blocks[*id]))
}

fn animates_emissive_colour(controller: &NifBlock) -> bool {
    controller.type_name == LIT_COLOUR_CONTROLLER && controller.get_field("Controlled Color").map(NifValue::as_i64) == Some(1)
}

fn controller_chain(nif: &NifFile, shader: &NifBlock) -> Vec<usize> {
    let link = |block: &NifBlock, field: &str| usize::try_from(block.get_field(field)?.as_i64()).ok().filter(|id| *id < nif.blocks.len());
    let mut chain = Vec::new();
    let mut next = link(shader, "Controller");
    while let Some(id) = next.filter(|id| !chain.contains(id)) {
        chain.push(id);
        next = link(&nif.blocks[id], "Next Controller");
    }
    chain
}

/// Non-standard blends (additive, modulated) always need the effect shader. A standard blend needs real transparency, since
/// many legacy opaque meshes leave blending on. FO4 gives an effect shape a room's directional light and four lamps but never
/// its ambient light, so a mostly solid one would be black in most rooms. Holes don't count: `has_holes` cuts them out. Only
/// the texels under the shape's own `surface` count, as a shared atlas can pair a glass with opaque cutlery.
pub fn shows_through(blend: (u32, u32), opacity: f32, diffuse: Option<&Path>, vertex_alpha: bool, surface: &[SurfacePoint]) -> bool {
    if blend != (BLEND_SRC_ALPHA, BLEND_INV_SRC_ALPHA) || opacity < 1.0 || vertex_alpha {
        return true;
    }
    surface_shares(diffuse, surface).is_some_and(|(opaque, empty)| opaque <= SOLID_SHARE * (1.0 - empty))
}

/// Whether a shape that stays lit has spots its texture leaves empty. It loses its blend, so without an alpha test the hidden
/// texels would fill them.
pub fn has_holes(diffuse: Option<&Path>, surface: &[SurfacePoint]) -> bool {
    surface_shares(diffuse, surface).is_some_and(|(_, empty)| empty > 0.005)
}

/// The opaque and the empty part of the surface; of the whole texture when there is no surface.
fn surface_shares(diffuse: Option<&Path>, surface: &[SurfacePoint]) -> Option<(f64, f64)> {
    let image = directxtex_native::read_dds_rgba_image(diffuse?).ok()?;
    let (width, height) = (image.width as usize, image.height as usize);
    let alpha_at = |&SurfacePoint { uv: (u, v), .. }: &SurfacePoint| {
        let x = (u.rem_euclid(1.0) * width as f32) as usize;
        let y = (v.rem_euclid(1.0) * height as f32) as usize;
        image.rgba[(y.min(height - 1) * width + x.min(width - 1)) * 4 + 3]
    };
    let texels: Vec<(u8, f64)> = if surface.is_empty() {
        image.rgba.chunks_exact(4).map(|texel| (texel[3], 1.0)).collect()
    } else {
        surface.iter().map(|point| (alpha_at(point), f64::from(point.area))).collect()
    };
    let whole: f64 = texels.iter().map(|&(_, area)| area).sum();
    let share = |counts: fn(u8) -> bool| texels.iter().filter(|&&(alpha, _)| counts(alpha)).map(|&(_, area)| area).sum::<f64>() / whole;
    Some((share(|alpha| alpha >= OPAQUE_ALPHA), share(|alpha| alpha <= EMPTY_ALPHA)))
}

pub struct SurfacePoint {
    pub uv: (f32, f32),
    pub area: f32,
}

/// Points spread evenly over the shader's triangles, each with the area it stands for. Counting vertices instead would let a
/// small detailed part, such as a camera's viewfinder, decide for the whole model.
pub fn shape_surface(nif: &NifFile, shader_id: usize) -> Vec<SurfacePoint> {
    let mut corners: Vec<[([f32; 3], (f32, f32)); 3]> = Vec::new();
    for shape in nif.blocks.iter().filter(|shape| shape.get_field("Shader Property").map(NifValue::as_i64) == Some(shader_id as i64)) {
        let (Some(positions), Some(triangles)) = (vertex_positions(shape), triangle_indices(shape)) else { continue };
        let Some(NifValue::Array(vertices)) = shape.get_field("Vertex Data") else { continue };
        let corner = |index: i32| {
            let index = usize::try_from(index).ok()?;
            let NifValue::Struct(fields) = vertices.get(index)? else { return None };
            let NifValue::Struct(uv) = fields.get("UV")? else { return None };
            Some((*positions.get(index)?, (value_f64(uv.get("u"))? as f32, value_f64(uv.get("v"))? as f32)))
        };
        corners.extend(triangles.iter().filter_map(|&[a, b, c]| Some([corner(a)?, corner(b)?, corner(c)?])));
    }
    let size = |&[(a, _), (b, _), (c, _)]: &[([f32; 3], (f32, f32)); 3]| (Vec3::from(b) - Vec3::from(a)).cross(Vec3::from(c) - Vec3::from(a)).length();
    let whole: f32 = corners.iter().map(size).sum();
    corners
        .iter()
        .filter(|triangle| size(triangle) > 0.0)
        .flat_map(|triangle| {
            let &[(_, uv_a), (_, uv_b), (_, uv_c)] = triangle;
            let steps = (SURFACE_POINTS * size(triangle) / whole).sqrt().ceil() as usize;
            let area = size(triangle) / (steps * steps) as f32;
            let at = move |b: f32, c: f32| {
                let mix = |a_value: f32, b_value: f32, c_value: f32| a_value * (1.0 - b - c) + b_value * b + c_value * c;
                SurfacePoint { uv: (mix(uv_a.0, uv_b.0, uv_c.0), mix(uv_a.1, uv_b.1, uv_c.1)), area }
            };
            let third = move |index: usize, thirds: f32| (index as f32 + thirds / 3.0) / steps as f32;
            (0..steps).flat_map(move |row| {
                (0..steps - row).flat_map(move |column| {
                    let upward = at(third(row, 1.0), third(column, 1.0));
                    let downward = (column + row + 1 < steps).then(|| at(third(row, 2.0), third(column, 2.0)));
                    [Some(upward), downward].into_iter().flatten()
                })
            })
        })
        .collect()
}

/// GetRenderPasses gives a blended non-decal lit shape no passes, and ApplyMaterialData leaves a blended NiAlphaProperty
/// alone when the BGSM has no alpha state, so the property must go. Alpha-tested shapes are left to the BGSM's test.
pub fn drop_blend_from_lit_shapes(nif: &mut NifFile, shader_ids: &HashSet<usize>) {
    let shape_is_blend_only = |nif: &NifFile, alpha_id: i64| {
        usize::try_from(alpha_id)
            .ok()
            .and_then(|id| nif.get_block(id))
            .filter(|block| block.type_name == ALPHA_PROPERTY)
            .and_then(|block| block.get_field("Flags"))
            .is_some_and(|flags| is_blend_only(flags.as_i64()))
    };
    let dropped: Vec<(usize, i64)> = nif
        .blocks
        .iter()
        .filter(|shape| {
            shape.get_field("Shader Property").is_some_and(|shader| usize::try_from(shader.as_i64()).is_ok_and(|id| shader_ids.contains(&id)))
        })
        .filter_map(|shape| Some((shape.block_id, shape.get_field("Alpha Property")?.as_i64())))
        .filter(|(_, alpha)| shape_is_blend_only(nif, *alpha))
        .collect();
    for (shape, _) in &dropped {
        nif.blocks[*shape].set_field("Alpha Property", NifValue::Ref(-1));
    }
    let still_used: HashSet<i64> = nif.blocks.iter().filter_map(|block| block.get_field("Alpha Property").map(NifValue::as_i64)).collect();
    let orphans: HashSet<usize> = dropped.iter().filter(|(_, alpha)| !still_used.contains(alpha)).map(|(_, alpha)| *alpha as usize).collect();
    if !orphans.is_empty() {
        remove_blocks(nif, orphans.into_iter().collect());
    }
}

/// Runs `read` with the vertices of the shader's shapes decoded; a loaded NIF keeps them as bytes.
pub fn with_shape_geometry<T>(nif: &mut NifFile, shader_id: usize, read: impl FnOnce(&NifFile) -> T) -> T {
    let raw_geometry: Vec<_> = nif.blocks.iter_mut()
        .filter(|shape| shape.get_field("Shader Property").map(NifValue::as_i64) == Some(shader_id as i64))
        .filter_map(|shape| shape.inflate_geometry().map(|raw| (shape.block_id, raw)))
        .collect();
    let result = read(nif);
    for (shape, raw) in raw_geometry {
        nif.blocks[shape].restore_raw_geometry(raw);
    }
    result
}

/// Creature models name no material, so nothing rewrites their NiAlphaProperty at load and every blended lit shape stays
/// without render passes. See-through shapes become effect shaders, cutouts keep only their test, the rest turn opaque.
pub fn draw_blended_shapes_without_material(nif: &mut NifFile, diffuse_file: &dyn Fn(&str) -> Option<PathBuf>) -> bool {
    let shaders: Vec<NifBlock> = nif.blocks.iter().filter(|block| block.type_name == LIGHTING_SHADER).cloned().collect();
    let (mut cutouts, mut holes, mut opaque, mut effects) = (HashSet::new(), HashSet::new(), HashSet::new(), false);
    for shader in &shaders {
        let id = shader.block_id;
        let decal = shader.get_field("Shader Flags 1").is_some_and(|flags| flags.as_i64() as u64 & SLSF1_ANY_DECAL != 0);
        let Some(alpha) = linked_alpha_settings(nif, id).filter(|alpha| alpha.blend && !decal) else { continue };
        // A test against 0 only skips empty texels: the blend still decides the look (robobrain domes).
        let look = AlphaSettings { test: alpha.test && alpha.threshold > 0, ..alpha };
        let effect = with_shape_geometry(nif, id, |nif| lit_effect_material(nif, shader, id, Some(look), diffuse_file));
        if let Some((material, flags_1, flags_2)) = effect {
            convert_lit_shader_to_effect(nif, id, String::new(), &material, flags_1, flags_2);
            effects = true;
        } else if alpha.test {
            cutouts.insert(id);
        } else if with_shape_geometry(nif, id, |nif| lit_shape_has_holes(nif, shader, id, Some(look), diffuse_file)) {
            holes.insert(id);
        } else if (alpha.source_blend_mode, alpha.destination_blend_mode) == (BLEND_SRC_ALPHA, BLEND_INV_SRC_ALPHA) {
            opaque.insert(id);
        }
        // shortcut: a tinting glass animated by a lit controller (Rex's skull cap) stays undrawn, as opaque it would hide
        // the brain; convert its controller to draw it.
    }
    let alphas = |nif: &NifFile, shaders: &HashSet<usize>| -> Vec<usize> {
        nif.blocks
            .iter()
            .filter(|shape| shape.get_field("Shader Property").is_some_and(|shader| usize::try_from(shader.as_i64()).is_ok_and(|id| shaders.contains(&id))))
            .filter_map(|shape| usize::try_from(shape.get_field("Alpha Property")?.as_i64()).ok())
            .collect()
    };
    for id in alphas(nif, &holes) {
        blend_to_alpha_test(&mut nif.blocks[id]);
    }
    for id in alphas(nif, &cutouts) {
        let flags = nif.blocks[id].get_field("Flags").map_or(0, NifValue::as_i64);
        nif.blocks[id].set_field("Flags", NifValue::UInt((flags & !ALPHA_BLEND_BIT) as u64));
    }
    let changed = effects || !cutouts.is_empty() || !holes.is_empty() || !opaque.is_empty();
    drop_blend_from_lit_shapes(nif, &opaque);
    if effects {
        remove_orphaned_texture_sets(nif);
    }
    changed
}

fn is_blend_only(flags: i64) -> bool {
    flags & ALPHA_BLEND_BIT != 0 && flags & ALPHA_TEST_BIT == 0
}

/// For a blend-only shape whose texture has real holes, where dropping the property would draw the
/// hidden texels. Vanilla FO4 hair is the same flag word (4333 becomes 4844).
pub fn blend_to_alpha_test(alpha: &mut NifBlock) {
    let flags = alpha.get_field("Flags").map_or(0, NifValue::as_i64);
    if is_blend_only(flags) {
        alpha.set_field("Flags", NifValue::UInt(((flags & !ALPHA_BLEND_BIT) | ALPHA_TEST_BIT) as u64));
        alpha.set_field("Threshold", NifValue::UInt(128));
    }
}

pub fn shape_has_vertex_alpha(nif: &NifFile, shader_id: usize, flags_1: u64) -> bool {
    flags_1 & SLSF1_VERTEX_ALPHA != 0
        && nif.blocks.iter().any(|shape| {
            shape.get_field("Shader Property").map(NifValue::as_i64) == Some(shader_id as i64)
                && matches!(shape.get_field("Vertex Data"), Some(NifValue::Array(vertices)) if vertices.iter().any(|vertex| match vertex {
                    NifValue::Struct(fields) => match fields.get("Vertex Colors") {
                        Some(NifValue::Struct(color)) => color.get("a").is_some_and(|alpha| alpha.as_i64() < i64::from(OPAQUE_ALPHA)),
                        _ => false,
                    },
                    _ => false,
                }))
        })
}

/// Values are the vanilla FO4 glass set (eyeglasses, windows, flight helmet): no depth write, non-occluder,
/// effect lit, falloff off so the source's own alpha decides the opacity.
pub fn effect_material(input: &LitEffectInput) -> bgem::BgemData {
    let self_lit = input.emission.is_some() || input.blend.1 == BLEND_ONE;
    let (color, scale) = input.emission.unwrap_or(([1.0; 3], 1.0));
    let env_map = input.env_map.clone().or_else(|| {
        select_cubemap_bgem(&input.diffuse).filter(|_| !self_lit).map(|(cubemap, scale)| (cubemap.to_string(), scale))
    });
    let [u_offset, v_offset, u_scale, v_scale] = input.uv;
    bgem::BgemData {
        header: BaseHeader {
            signature: bgem::BGEM_SIGNATURE,
            version: 2,
            tile_u: input.tile_u,
            tile_v: input.tile_v,
            u_offset,
            v_offset,
            u_scale,
            v_scale,
            alpha: input.alpha,
            alpha_blend_mode0: 1,
            alpha_blend_mode1: input.blend.0,
            alpha_blend_mode2: input.blend.1,
            alpha_test_ref: 128,
            zbuffer_test: true,
            two_sided: input.two_sided,
            non_occluder: true,
            env_mapping: Some(env_map.is_some()),
            env_mapping_mask_scale: Some(env_map.as_ref().map_or(1.0, |(_, scale)| *scale)),
            ..BaseHeader::default()
        },
        BaseTexture: input.diffuse.clone(),
        NormalTexture: input.normal.clone(),
        EnvmapTexture: env_map.map(|(cubemap, _)| cubemap).unwrap_or_default(),
        EnvmapMaskTexture: input.env_mask.clone(),
        EffectLightingEnabled: !self_lit,
        BaseColor: color,
        BaseColorScale: scale,
        FalloffStartAngle: 1.0,
        FalloffStartOpacity: 1.0,
        FalloffStopOpacity: 1.0,
        LightingInfluence: if self_lit { 0.0 } else { 1.0 },
        SoftDepth: 100.0,
        ..bgem::BgemData::default()
    }
}

/// Rewrites a lighting shader in place, so its shapes and their skinning and NiAlphaProperty keep their
/// references. Every remaining shader field comes from `material`, which CK's finalization also trusts.
pub fn convert_lit_shader_to_effect(
    nif: &mut NifFile,
    shader_id: usize,
    material_name: String,
    material: &bgem::BgemData,
    flags_1: u64,
    flags_2: u64,
) {
    let block = &mut nif.blocks[shader_id];
    let controller = block.get_field("Controller").cloned().unwrap_or(NifValue::Ref(-1));
    block.type_name = EFFECT_SHADER.to_string();
    block.fields = effect_shader_fields(material_name, controller);
    block.remainder.clear();
    let effect_flags_1 = flags_1 & (SLSF1_SKINNED | SLSF1_VERTEX_ALPHA)
        | if material.EffectLightingEnabled { SLSF1_EXTERNAL_EMITTANCE } else { 0 };
    let effect_flags_2 = flags_2 & SLSF2_VERTEX_COLORS | SLSF2_TRANSFORM_CHANGED;
    for field in ["Shader Flags 1", "Shader Flags 1:FO4"] {
        block.set_field(field, NifValue::UInt(effect_flags_1));
    }
    for field in ["Shader Flags 2", "Shader Flags 2:FO4"] {
        block.set_field(field, NifValue::UInt(effect_flags_2));
    }
    apply_bgem_to_effect_shader(block, material);
    let controllers = controller_chain(nif, &nif.blocks[shader_id]);
    if !controllers.is_empty() {
        retarget_colour_controllers(nif, &controllers);
    }
}

fn retarget_colour_controllers(nif: &mut NifFile, controllers: &[usize]) {
    for id in controllers {
        nif.blocks[*id].type_name = EFFECT_COLOUR_CONTROLLER.to_string();
        nif.blocks[*id].set_field("Controlled Color", NifValue::UInt(0));
    }
    for sequence in nif.blocks.iter_mut().filter(|block| block.type_name == "NiControllerSequence") {
        let Some(NifValue::Array(mut links)) = sequence.get_field("Controlled Blocks").cloned() else { continue };
        for link in &mut links {
            let NifValue::Struct(fields) = link else { continue };
            if fields.get("Controller").is_some_and(|id| usize::try_from(id.as_i64()).is_ok_and(|id| controllers.contains(&id))) {
                for (field, value) in [("Property Type", EFFECT_SHADER), ("Controller Type", EFFECT_COLOUR_CONTROLLER), ("Controller ID", "0")] {
                    fields.insert(field.to_string(), NifValue::String(value.to_string()));
                }
            }
        }
        sequence.set_field("Controlled Blocks", NifValue::Array(links));
    }
    // The writer takes block types from the header table.
    nif.rebuild_header();
}

/// Texture sets the conversion left behind. Separate from the rewrite because it renumbers blocks.
pub fn remove_orphaned_texture_sets(nif: &mut NifFile) {
    let used: HashSet<i64> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == LIGHTING_SHADER)
        .filter_map(|block| block.get_field("Texture Set").map(NifValue::as_i64))
        .collect();
    let orphans = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == TEXTURE_SET && !used.contains(&(block.block_id as i64)))
        .map(|block| block.block_id)
        .collect();
    remove_blocks(nif, orphans);
}

pub fn source_data_root(nif_source: &Path) -> Option<PathBuf> {
    let mut current = nif_source.parent()?;
    loop {
        if current
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("meshes"))
        {
            return current.parent().map(Path::to_path_buf);
        }
        current = current.parent()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::access::triangle_value;

    fn glass(blend: (u32, u32)) -> LitEffectInput {
        LitEffectInput {
            diffuse: "clutter/glass.dds".into(),
            normal: "clutter/glass_n.dds".into(),
            env_mask: "clutter/glass_s.dds".into(),
            env_map: None,
            blend,
            alpha: 0.75,
            two_sided: true,
            tile_u: true,
            tile_v: false,
            uv: [0.1, 0.2, 2.0, 3.0],
            emission: None,
        }
    }

    #[test]
    fn only_undrawable_shapes_are_candidates() {
        let blend = Some((6, 7));
        assert_eq!(effect_blend(blend, false, 1), blend);
        assert_eq!(effect_blend(blend, true, 1), None, "cutouts stay lit");
        assert_eq!(effect_blend(None, false, 1), None);
        for bit in [10, 17, 18, 21, 26, 27] {
            assert_eq!(effect_blend(blend, false, 1 << bit), None, "bit {bit}");
        }
    }

    #[test]
    fn a_blended_lit_shape_loses_its_alpha_property_but_a_cutout_or_other_user_keeps_one() {
        let mut nif = NifFile::new("fo4");
        let add_alpha = |nif: &mut NifFile, flags: u64| {
            let alpha = nif.add_block(ALPHA_PROPERTY, None);
            nif.blocks[alpha].set_field("Flags", NifValue::UInt(flags));
            alpha
        };
        let blended = add_alpha(&mut nif, 4333);
        let cutout = add_alpha(&mut nif, 4844 | 1);
        let shared = add_alpha(&mut nif, 4333);
        let lit = nif.add_block(LIGHTING_SHADER, None);
        let effect = nif.add_block(EFFECT_SHADER, None);
        let add_shape = |nif: &mut NifFile, shader: usize, alpha: usize| {
            let shape = nif.add_block("BSTriShape", None);
            nif.blocks[shape].set_field("Shader Property", NifValue::Ref(shader as i32));
            nif.blocks[shape].set_field("Alpha Property", NifValue::Ref(alpha as i32));
            shape
        };
        let glass = add_shape(&mut nif, lit, blended);
        let fence = add_shape(&mut nif, lit, cutout);
        let window = add_shape(&mut nif, lit, shared);
        let sign = add_shape(&mut nif, effect, shared);
        let (glass_name, fence_name, window_name, sign_name) = ("glass", "fence", "window", "sign");
        for (shape, name) in [(glass, glass_name), (fence, fence_name), (window, window_name), (sign, sign_name)] {
            nif.blocks[shape].set_field("Name", NifValue::String(name.into()));
        }

        drop_blend_from_lit_shapes(&mut nif, &HashSet::from([lit]));

        let alpha_of = |name: &str| {
            let shape = nif.blocks.iter().find(|block| matches!(block.get_field("Name"), Some(NifValue::String(value)) if value == name)).unwrap();
            shape.get_field("Alpha Property").unwrap().as_i64()
        };
        assert_eq!(alpha_of("glass"), -1, "a blend-only lit shape would have no render passes");
        assert_eq!(alpha_of("window"), -1);
        assert!(alpha_of("fence") >= 0, "the BGSM's alpha test still rewrites this property");
        assert!(alpha_of("sign") >= 0, "effect shapes draw blended");
        assert_eq!(nif.blocks.iter().filter(|block| block.type_name == ALPHA_PROPERTY).count(), 2, "only the unused property goes");
    }

    #[test]
    fn shapes_the_engine_already_draws_stay_untouched() {
        let mut nif = NifFile::new("fo4");
        for (shader_type, flags_1, alpha_flags) in
            [(LIGHTING_SHADER, 0, Some(4844)), (LIGHTING_SHADER, 0, None), (LIGHTING_SHADER, 1 << 26, Some(4845)), (EFFECT_SHADER, 0, Some(4845))]
        {
            let shader = nif.add_block(shader_type, None);
            nif.blocks[shader].set_field("Shader Flags 1", NifValue::UInt(flags_1));
            let shape = nif.add_block("BSTriShape", None);
            nif.blocks[shape].set_field("Shader Property", NifValue::Ref(shader as i32));
            if let Some(flags) = alpha_flags {
                let alpha = nif.add_block(ALPHA_PROPERTY, None);
                nif.blocks[alpha].set_field("Flags", NifValue::UInt(flags));
                nif.blocks[shape].set_field("Alpha Property", NifValue::Ref(alpha as i32));
            }
        }
        let before = format!("{:?}", nif.blocks);
        assert!(!draw_blended_shapes_without_material(&mut nif, &|_| None));
        assert_eq!(format!("{:?}", nif.blocks), before);
    }

    #[test]
    fn opacity_gate_reads_only_the_shapes_own_texels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("atlas.dds");
        // A 64x64 atlas, opaque except for one 8-texel-wide column: 87.5% opaque overall, 12.5% glass.
        let mut rgba = vec![255u8; 64 * 64 * 4];
        for texel in rgba.chunks_exact_mut(4).enumerate().filter(|(index, _)| index % 64 < 8).map(|(_, texel)| texel) {
            texel[3] = 0;
        }
        directxtex_native::write_dds_rgba_image(&path, 64, 64, &rgba, "R8G8B8A8_UNORM", false).unwrap();
        let points = |uvs: [(f32, f32); 3]| uvs.map(|uv| SurfacePoint { uv, area: 1.0 });
        let glass_uvs = points([(0.05, 0.25), (0.06, 0.75), (0.1, 0.5)]);
        let cutlery_uvs = points([(0.5, 0.25), (0.75, 0.75), (0.9, 0.5)]);
        assert!(shows_through((6, 7), 1.0, Some(&path), false, &glass_uvs), "the glass samples its clear column");
        assert!(!shows_through((6, 7), 1.0, Some(&path), false, &cutlery_uvs), "opaque cutlery on the same atlas stays lit");
        assert!(shows_through((6, 7), 0.5, Some(&path), false, &cutlery_uvs), "a half-transparent material shows through an opaque texture");

        let partly_clear = [((0.05, 0.5), 1.0), ((0.5, 0.5), 2.0)].map(|(uv, area)| SurfacePoint { uv, area });
        assert!(!shows_through((6, 7), 1.0, Some(&path), false, &partly_clear), "a flag with holes stays lit");
        rgba.chunks_exact_mut(4).filter(|texel| texel[3] == 0).for_each(|texel| texel[3] = 128);
        let visor = dir.path().join("visor.dds");
        directxtex_native::write_dds_rgba_image(&visor, 64, 64, &rgba, "R8G8B8A8_UNORM", false).unwrap();
        assert!(shows_through((6, 7), 1.0, Some(&visor), false, &partly_clear), "a helmet with a visor does not");

        // A large opaque quad and, on the clear column, a small one with nine times its vertices.
        let corner = |x: f64, y: f64, u: f64, v: f64| {
            let fields = |pairs: &[(&str, f64)]| {
                NifValue::Struct(pairs.iter().map(|(name, value)| (name.to_string(), NifValue::Float(*value))).collect())
            };
            NifValue::Struct([("Vertex".to_string(), fields(&[("x", x), ("y", y), ("z", 0.0)])), ("UV".to_string(), fields(&[("u", u), ("v", v)]))].into_iter().collect())
        };
        let quad = |size: f64, u: f64| [corner(0.0, 0.0, u, 0.1), corner(size, 0.0, u, 0.9), corner(size, size, u, 0.9), corner(0.0, size, u, 0.1)];
        let mut vertices: Vec<NifValue> = quad(10.0, 0.5).into();
        (0..9).for_each(|_| vertices.extend(quad(1.0, 0.05)));
        let triangles = (0..10).flat_map(|quad| [[0, 1, 2], [0, 2, 3]].map(|triangle| triangle_value(triangle.map(|index| index + quad * 4)))).collect();
        let mut nif = NifFile::new("fo4");
        let shader = nif.add_block(LIGHTING_SHADER, None);
        let shape = nif.add_block("BSTriShape", None);
        nif.blocks[shape].set_field("Shader Property", NifValue::Ref(shader as i32));
        nif.blocks[shape].set_field("Vertex Data", NifValue::Array(vertices));
        nif.blocks[shape].set_field("Triangles", NifValue::Array(triangles));
        let surface = shape_surface(&nif, shader);
        assert!((surface.iter().map(|point| point.area).sum::<f32>() - 218.0).abs() < 0.1, "the points cover every triangle once");
        assert!(!shows_through((6, 7), 1.0, Some(&path), false, &surface), "a small clear part does not make the model glass");
        assert!(has_holes(Some(&path), &surface) && !has_holes(Some(&path), &cutlery_uvs), "the clear part of a lit shape is cut out");
    }

    #[test]
    fn glass_matches_the_vanilla_field_set() {
        let material = effect_material(&glass((6, 7)));
        let header = &material.header;
        assert_eq!(header.signature, bgem::BGEM_SIGNATURE);
        assert_eq!(header.version, 2);
        assert_eq!((header.alpha_blend_mode0, header.alpha_blend_mode1, header.alpha_blend_mode2), (1, 6, 7));
        assert!(!header.zbuffer_write && header.zbuffer_test && header.non_occluder && header.two_sided);
        assert_eq!(header.alpha, 0.75);
        assert_eq!((header.u_scale, header.v_scale), (2.0, 3.0));
        assert!(material.EffectLightingEnabled && !material.FalloffEnabled && !material.SoftEnabled);
        assert_eq!((material.LightingInfluence, material.BaseColor, material.BaseColorScale), (1.0, [1.0; 3], 1.0));
        assert_eq!(material.EnvmapMaskTexture, "clutter/glass_s.dds");
        assert_eq!(header.env_mapping, Some(true), "glass without a source cubemap takes the default one");
        assert!(!material.EnvmapTexture.is_empty());
        let reread = bgem::parse(&bgem::write(&material)).unwrap();
        assert_eq!(reread.header.env_mapping, Some(true));
        assert_eq!(reread.NormalTexture.trim_end_matches('\0'), "clutter/glass_n.dds");
    }

    #[test]
    fn self_lit_shapes_skip_lighting_and_the_default_reflection() {
        let additive = effect_material(&glass((6, 0)));
        assert!(!additive.EffectLightingEnabled);
        assert_eq!(additive.LightingInfluence, 0.0);
        assert_eq!(additive.header.env_mapping, Some(false));
        let glowing = effect_material(&LitEffectInput { emission: Some(([1.0, 0.5, 0.0], 3.0)), ..glass((6, 7)) });
        assert_eq!((glowing.BaseColor, glowing.BaseColorScale), ([1.0, 0.5, 0.0], 3.0));
        assert!(!glowing.EffectLightingEnabled);
        let authored = effect_material(&LitEffectInput { env_map: Some(("shared/x_e.dds".into(), 0.4)), ..glass((6, 7)) });
        assert_eq!((authored.EnvmapTexture.as_str(), authored.header.env_mapping_mask_scale), ("shared/x_e.dds", Some(0.4)));
    }

    #[test]
    fn a_tinting_glass_keeps_its_animated_emissive_as_an_effect() {
        let mut nif = NifFile::new("fo4");
        let shader = nif.add_block(LIGHTING_SHADER, None);
        let glow = nif.add_block(LIT_COLOUR_CONTROLLER, None);
        nif.blocks[glow].set_field("Controlled Color", NifValue::UInt(1));
        nif.blocks[glow].set_field("Target", NifValue::Ref(shader as i32));
        nif.blocks[shader].set_field("Controller", NifValue::Ref(glow as i32));
        let link = [
            ("Controller", NifValue::Ref(glow as i32)),
            ("Property Type", NifValue::String(LIGHTING_SHADER.into())),
            ("Controller Type", NifValue::String(LIT_COLOUR_CONTROLLER.into())),
            ("Controller ID", NifValue::String("1".into())),
        ];
        let sequence = nif.add_block("NiControllerSequence", None);
        let links = NifValue::Array(vec![NifValue::Struct(link.into_iter().map(|(name, value)| (name.to_string(), value)).collect())]);
        nif.blocks[sequence].set_field("Controlled Blocks", links);

        let needs_lit = |nif: &NifFile, blend| controllers_need_lit(nif, &nif.blocks[shader], blend);
        assert!(!needs_lit(&nif, (1, 2)));
        assert!(needs_lit(&nif, (6, 7)), "a standard blend stays lit, masked by its glow map");
        nif.blocks[glow].set_field("Controlled Color", NifValue::UInt(0));
        assert!(needs_lit(&nif, (1, 2)), "the effect shader has no specular colour");
        nif.blocks[glow].set_field("Controlled Color", NifValue::UInt(1));

        let material = effect_material(&LitEffectInput { emission: Some(([0.2; 3], 12.0)), ..glass((1, 2)) });
        convert_lit_shader_to_effect(&mut nif, shader, String::new(), &material, 0, 0);

        assert_eq!(nif.blocks[shader].get_field("Controller"), Some(&NifValue::Ref(glow as i32)));
        assert!(!nif.header.block_type_names.iter().any(|name| name == LIT_COLOUR_CONTROLLER), "the writer reads the header's types");
        assert_eq!(nif.blocks[glow].type_name, EFFECT_COLOUR_CONTROLLER);
        assert_eq!(nif.blocks[glow].get_field("Controlled Color"), Some(&NifValue::UInt(0)));
        let Some(NifValue::Array(links)) = nif.blocks[sequence].get_field("Controlled Blocks") else { panic!("links") };
        let NifValue::Struct(link) = &links[0] else { panic!("link") };
        for (field, value) in [("Property Type", EFFECT_SHADER), ("Controller Type", EFFECT_COLOUR_CONTROLLER), ("Controller ID", "0")] {
            assert_eq!(link.get(field), Some(&NifValue::String(value.into())), "{field}");
        }
    }

    #[test]
    fn rewriting_keeps_skinning_flags_and_drops_lit_ones() {
        let mut nif = NifFile::new("fo4");
        let set = nif.add_block(TEXTURE_SET, None);
        let shader = nif.add_block(LIGHTING_SHADER, None);
        nif.blocks[shader].set_field("Texture Set", NifValue::Ref(set as i32));
        let material = effect_material(&glass((6, 7)));
        convert_lit_shader_to_effect(&mut nif, shader, r"materials\x\glass.bgem".into(), &material, 1 | SLSF1_SKINNED | (1 << 31), 1 | SLSF2_VERTEX_COLORS);
        remove_orphaned_texture_sets(&mut nif);
        assert!(!nif.blocks.iter().any(|block| block.type_name == TEXTURE_SET), "the texture set had no other user");
        let block = nif.blocks.iter().find(|block| block.type_name == EFFECT_SHADER).unwrap();
        assert_eq!(block.type_name, EFFECT_SHADER);
        assert!(block.get_field("Texture Set").is_none());
        let flags = |field: &str| block.get_field(field).unwrap().as_i64() as u64;
        let flags_1 = flags("Shader Flags 1");
        assert_eq!(flags_1 & SLSF1_SKINNED, SLSF1_SKINNED);
        assert_eq!(flags_1 & 1, 0, "Specular is a lit flag");
        assert_ne!(flags_1 & (1 << 31), 0, "ZBuffer_Test");
        assert_ne!(flags_1 & (1 << 7), 0, "Environment_Mapping");
        assert_ne!(flags_1 & SLSF1_EXTERNAL_EMITTANCE, 0);
        let flags_2 = flags("Shader Flags 2");
        assert_eq!(flags_2 & 1, 0, "no ZBuffer_Write");
        assert_ne!(flags_2 & SLSF2_VERTEX_COLORS, 0);
        assert_ne!(flags_2 & (1 << 30), 0, "Effect_Lighting");
    }
}
