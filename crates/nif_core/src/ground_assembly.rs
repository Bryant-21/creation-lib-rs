//! Ground models for assemblies FO76 builds from connect points (backpacks: a layout of parent points with
//! the skin and flair models attached). FO4 draws an item's world model and attaches its object-mod models
//! to that, so the ground model carries the attached model's geometry, the layout's other parent points for
//! the remaining mods, and collision.

use crate::model::{NifFile, NifValue};
use crate::operations::access::{ref_list, rotation_value};
use crate::operations::nif_file_ext::Transform;

const PARENTS: &str = "BSConnectPoint::Parents";

/// `model` baked at `layout`'s parent point `point`, which the result leaves out so the mod carrying `model` is not attached
/// twice. `layout`'s other parent points stay. `name` must end in `_go`, which gives the root dynamic ground-object collision.
/// Refuses a rotated point.
pub fn connect_point_ground_model(model: &NifFile, layout: &NifFile, point: &str, name: &str) -> Result<NifFile, String> {
    let parents = layout.blocks.iter().find(|b| b.type_name == PARENTS).ok_or("the layout has no parent connect points")?;
    let Some(NifValue::Array(points)) = parents.get_field("Connect Points") else {
        return Err("the layout's parent connect points are unreadable".into());
    };
    let point_name = |p: &NifValue| match p {
        NifValue::Struct(fields) => match fields.get("Name") {
            Some(NifValue::String(name)) => Some(name.clone()),
            _ => None,
        },
        _ => None,
    };
    let (at, kept): (Vec<&NifValue>, Vec<&NifValue>) = points.iter().partition(|p| point_name(p).as_deref() == Some(point));
    let NifValue::Struct(at) = at.first().ok_or_else(|| format!("the layout has no {point}"))? else { unreachable!() };
    let offset = at.get("Translation").and_then(vec3).ok_or_else(|| format!("{point} has no translation"))?;
    let scale = number(at.get("Scale")).unwrap_or(1.0);
    if !at.get("Rotation").and_then(quaternion).is_some_and(|q| (q[0].abs() - 1.0).abs() < 1e-4) || (scale - 1.0).abs() > 1e-4 {
        return Err(format!("{point} is rotated or scaled"));
    }

    let mut nif = model.clone();
    let root = nif.header.footer_roots.first().and_then(|r| usize::try_from(*r).ok()).filter(|r| *r < nif.blocks.len()).unwrap_or(0);
    let children: Vec<usize> = ref_list(nif.blocks[root].get_field("Children")).into_iter().filter_map(|c| usize::try_from(c).ok()).collect();
    // The layout's points are in its parent bone's frame. A skinned model carries that bone and its geometry follows it,
    // so the model moves into the bone's frame (the worn skin ignores the point's offset); otherwise the engine sets an
    // attached model's root transform, so the point's offset goes on the root's children.
    let bone = layout_parent_bone(layout);
    let skinned_bone = nif.blocks.iter().any(|b| b.type_name == "BSSkin::Instance").then(|| {
        children.iter().copied().find(|&id| {
            nif.blocks.get(id).is_some_and(|b| {
                b.type_name == "NiNode" && matches!(b.get_field("Name"), Some(NifValue::String(name)) if name.eq_ignore_ascii_case(&bone))
            })
        })
    });
    if let Some(Some(bone)) = skinned_bone {
        let into_bone = inverse(&Transform::from_block(&nif.blocks[bone]));
        for &child in &children {
            let Some(block) = nif.blocks.get_mut(child).filter(|b| b.fields.contains_key("Translation")) else { continue };
            let moved = into_bone.compose(&Transform::from_block(block));
            let rows = std::array::from_fn(|i| std::array::from_fn(|j| moved.rotation[j][i]));
            block.set_field("Translation", NifValue::Vec3(moved.translation.map(|v| v as f32)));
            block.set_field("Rotation", rotation_value(rows));
            block.set_field("Scale", NifValue::Float(moved.scale));
            block.original_bytes = None;
        }
    } else {
        for &child in &children {
            let Some(block) = nif.blocks.get_mut(child) else { continue };
            let Some(translation) = block.fields.get_mut("Translation") else { continue };
            let t = vec3(translation).unwrap_or([0.0; 3]);
            *translation = NifValue::Vec3([t[0] + offset[0], t[1] + offset[1], t[2] + offset[2]]);
            block.original_bytes = None;
        }
    }

    let mut extras: Vec<i32> = ref_list(nif.blocks[root].get_field("Extra Data List"))
        .into_iter()
        .filter(|&id| usize::try_from(id).ok().and_then(|id| nif.get_block(id)).is_none_or(|b| !b.type_name.starts_with("BSConnectPoint")))
        .collect();
    let mut fields = parents.fields.clone();
    fields.insert("Num Connect Points".into(), NifValue::UInt(kept.len() as u64));
    fields.insert("Connect Points".into(), NifValue::Array(kept.into_iter().cloned().collect()));
    extras.push(nif.add_block(PARENTS, Some(fields)) as i32);
    nif.blocks[root].set_field("Num Extra Data List", NifValue::UInt(extras.len() as u64));
    nif.blocks[root].set_field("Extra Data List", NifValue::Array(extras.into_iter().map(NifValue::Ref).collect()));
    nif.blocks[root].set_field("Name", NifValue::String(name.to_string()));
    nif.blocks[root].original_bytes = None;

    let reachable = crate::skin::first_person::reachable_from_root(&nif);
    let unreachable: Vec<usize> = (0..nif.blocks.len()).filter(|id| !reachable.contains(id)).collect();
    nif.remove_blocks(&unreachable);
    nif.rebuild_header();
    let mut report = crate::convert_file::ConvertFileReport::default();
    crate::convert_file::synthesize_fo76_loose_item_collision(&mut nif, &mut report, None, false);
    if !nif.blocks.iter().any(|b| b.type_name == "bhkNPCollisionObject") {
        return Err(format!("no collision: {}", report.warnings.join("; ")));
    }
    Ok(nif)
}

/// The layout's `Prn` bone; a skin's own layout that names none hangs from `Chest`, as the shared layouts do.
fn layout_parent_bone(layout: &NifFile) -> String {
    layout
        .blocks
        .iter()
        .filter(|b| b.type_name == "NiStringExtraData")
        .filter(|b| matches!(b.get_field("Name"), Some(NifValue::String(name)) if name.trim_end_matches('\0').eq_ignore_ascii_case("Prn")))
        .find_map(|b| match b.get_field("String Data") {
            Some(NifValue::String(bone)) if !bone.trim_end_matches('\0').is_empty() => Some(bone.trim_end_matches('\0').to_owned()),
            _ => None,
        })
        .unwrap_or_else(|| "Chest".to_owned())
}

fn inverse(t: &Transform) -> Transform {
    let r = &t.rotation;
    let rotation = std::array::from_fn(|i| std::array::from_fn(|j| r[j][i]));
    let scale = 1.0 / t.scale;
    let unscaled = Transform { rotation, translation: [0.0; 3], scale }.apply(t.translation);
    Transform { rotation, translation: unscaled.map(|v| -v), scale }
}

fn number(value: Option<&NifValue>) -> Option<f64> {
    match value? {
        NifValue::Float(v) => Some(*v),
        NifValue::Int(v) => Some(*v as f64),
        NifValue::UInt(v) => Some(*v as f64),
        _ => None,
    }
}

fn vec3(value: &NifValue) -> Option<[f32; 3]> {
    match value {
        NifValue::Vec3(v) => Some(*v),
        NifValue::Struct(f) => Some([number(f.get("x"))? as f32, number(f.get("y"))? as f32, number(f.get("z"))? as f32]),
        _ => None,
    }
}

/// (w, x, y, z)
fn quaternion(value: &NifValue) -> Option<[f32; 4]> {
    match value {
        NifValue::Quaternion(q) => Some(*q),
        NifValue::Struct(f) => Some([
            number(f.get("w"))? as f32,
            number(f.get("x"))? as f32,
            number(f.get("y"))? as f32,
            number(f.get("z"))? as f32,
        ]),
        _ => None,
    }
}
