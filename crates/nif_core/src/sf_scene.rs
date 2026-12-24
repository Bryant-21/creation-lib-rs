use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;

use crate::bone_edit::quat_util::quat_to_matrix;
use crate::model::{NifBlock, NifFile, NifValue};
use crate::operations::nif_file_ext::Transform;
use crate::sf_weapon_nodes::WeaponBonePlan;

/// Copies the node tree and applies the weapon bone plan. Returns (source child -> output parent,
/// source node -> output node).
pub(crate) fn preserve_weapon_scene(
    source: &NifFile,
    dest: &mut NifFile,
    root: usize,
    plan: &WeaponBonePlan,
) -> Result<(HashMap<usize, usize>, HashMap<usize, usize>), String> {
    let rename = plan.renames();
    let mut parents = HashMap::new();
    let mut nodes = HashMap::new();
    let mut visited = HashSet::new();
    copy_node(source, dest, root, 0, &rename, &mut parents, &mut nodes, &mut visited)?;
    let top_level: HashMap<String, usize> = crate::sf_weapon_nodes::receiver_children(source, root)
        .into_iter()
        .filter_map(|id| match source.get_block(id)?.get_field("Name") {
            Some(NifValue::String(name)) => Some((name.to_ascii_lowercase(), id)),
            _ => None,
        })
        .collect();
    let find = |node: &str| top_level.get(&node.to_ascii_lowercase()).copied();
    let rest = |id: usize| Transform::from_block(&source.blocks[id]);
    let mut moves: Vec<(usize, usize, Transform)> = Vec::new();
    for follower in &plan.followers {
        if let (Some(node), Some(leader)) = (find(&follower.node), find(&follower.leader)) {
            moves.push((node, leader, Transform { rotation: quat_to_matrix(follower.rotation), translation: follower.translation, scale: 1.0 }));
        }
    }
    for bone in &plan.bones {
        if let (Some(node), Some(parent)) = (find(&bone.node), bone.parent.as_deref().and_then(find)) {
            moves.push((node, parent, relative_transform(&rest(parent), &rest(node))));
        }
    }
    for (node, new_parent, local) in moves {
        let (Some(&out), Some(&out_parent)) = (nodes.get(&node), nodes.get(&new_parent)) else { continue };
        detach(dest, 0, out);
        attach(dest, out_parent, out);
        let block = &mut dest.blocks[out];
        block.set_field("Translation", NifValue::Vec3(local.translation.map(|v| (v * 69.99125) as f32)));
        block.set_field("Rotation", NifValue::Matrix33(local.rotation.map(|row| row.map(|v| v as f32))));
        block.set_field("Scale", NifValue::Float(1.0));
        parents.insert(node, out_parent);
    }
    Ok((parents, nodes))
}

/// `inv(parent) * child` for unscaled rigid transforms.
fn relative_transform(parent: &Transform, child: &Transform) -> Transform {
    let r = &parent.rotation;
    let transpose: [[f64; 3]; 3] = std::array::from_fn(|i| std::array::from_fn(|j| r[j][i]));
    let delta: [f64; 3] = std::array::from_fn(|i| child.translation[i] - parent.translation[i]);
    Transform {
        rotation: std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| transpose[i][k] * child.rotation[k][j]).sum())),
        translation: std::array::from_fn(|i| (0..3).map(|k| transpose[i][k] * delta[k]).sum()),
        scale: 1.0,
    }
}

fn detach(nif: &mut NifFile, parent: usize, child: usize) {
    let block = &mut nif.blocks[parent];
    let mut children = match block.get_field("Children") {
        Some(NifValue::Array(v)) => v.clone(),
        _ => Vec::new(),
    };
    children.retain(|c| !matches!(c, NifValue::Ref(id) if *id == child as i32));
    block.set_field("Num Children", NifValue::UInt(children.len() as u64));
    block.set_field("Children", NifValue::Array(children));
}

fn copy_node(
    source: &NifFile,
    dest: &mut NifFile,
    id: usize,
    output: usize,
    rename: &[(String, String)],
    parents: &mut HashMap<usize, usize>,
    nodes: &mut HashMap<usize, usize>,
    visited: &mut HashSet<usize>,
) -> Result<(), String> {
    nodes.insert(id, output);
    if !visited.insert(id) {
        return Err("Starfield weapon scene has shared or cyclic nodes".into());
    }
    let block = source
        .get_block(id)
        .ok_or("Starfield weapon scene has a missing node")?;
    for key in ["Name", "Translation", "Rotation", "Scale"] {
        if let Some(value) = block.get_field(key) {
            let value = if key == "Translation" {
                scale_translation(value)?
            } else {
                value.clone()
            };
            dest.blocks[output].set_field(key, value);
        }
    }
    if let Some(NifValue::String(name)) = block.get_field("Name") {
        if let Some(bone) = crate::sf_weapon_nodes::renamed(rename, name) {
            dest.blocks[output].set_field("Name", NifValue::String(bone.to_string()));
        }
    }
    dest.blocks[output].set_field("Flags", NifValue::UInt(14));
    copy_extras(source, block, dest, output, rename)?;
    let Some(NifValue::Array(children)) = block.get_field("Children") else {
        return Ok(());
    };
    for child in children {
        let NifValue::Ref(child) = child else {
            return Err("invalid weapon child reference".into());
        };
        if *child < 0 {
            continue;
        }
        let child = *child as usize;
        let child_block = source.get_block(child).ok_or("missing weapon child")?;
        parents.insert(child, output);
        if child_block.type_name == "BSGeometry" {
            continue;
        }
        if child_block.type_name == "NiPointLight" {
            let id = dest.add_block("NiPointLight", Some(fo4_point_light(child_block)?));
            attach(dest, output, id);
            continue;
        }
        if child_block.get_field("Children").is_none() {
            continue;
        }
        let new_id = dest.add_block("NiNode", None);
        attach(dest, output, new_id);
        copy_node(source, dest, child, new_id, rename, parents, nodes, visited)?;
    }
    Ok(())
}

pub(crate) fn copy_shape_transform(source: &NifBlock, dest: &mut NifBlock) -> Result<(), String> {
    for key in ["Translation", "Rotation", "Scale"] {
        if let Some(value) = source.get_field(key) {
            dest.set_field(
                key,
                if key == "Translation" {
                    scale_translation(value)?
                } else {
                    value.clone()
                },
            );
        }
    }
    Ok(())
}

fn copy_extras(
    source: &NifFile,
    block: &NifBlock,
    dest: &mut NifFile,
    output: usize,
    rename: &[(String, String)],
) -> Result<(), String> {
    let Some(NifValue::Array(extras)) = block.get_field("Extra Data List") else {
        return Ok(());
    };
    let mut copied = Vec::new();
    for extra in extras {
        let Some(extra) = (match extra {
            NifValue::Ref(id) if *id >= 0 => source.get_block(*id as usize),
            _ => None,
        }) else {
            continue;
        };
        if !matches!(
            extra.type_name.as_str(),
            "BSConnectPoint::Parents" | "BSConnectPoint::Children" | "NiStringExtraData"
        ) {
            continue;
        }
        let mut fields = extra.fields.clone();
        if extra.type_name == "BSConnectPoint::Parents" {
            if let Some(NifValue::Array(points)) = fields.get_mut("Connect Points") {
                for point in points {
                    let NifValue::Struct(point) = point else {
                        return Err("invalid weapon connect point".into());
                    };
                    if let Some(translation) = point.get_mut("Translation") {
                        *translation = scale_translation(translation)?;
                    }
                    if let Some(NifValue::String(parent)) = point.get_mut("Parent") {
                        if let Some(bone) = crate::sf_weapon_nodes::renamed(rename, parent) {
                            *parent = bone.to_string();
                        }
                    }
                }
            }
        }
        let id = dest.add_block(&extra.type_name, Some(fields));
        copied.push(NifValue::Ref(id as i32));
    }
    dest.blocks[output].set_field("Num Extra Data List", NifValue::UInt(copied.len() as u64));
    dest.blocks[output].set_field("Extra Data List", NifValue::Array(copied));
    Ok(())
}

/// Starfield stores the radius (`Specular Color.r`) in metres and the dimmer 100x the FO4 value.
fn fo4_point_light(light: &NifBlock) -> Result<IndexMap<String, NifValue>, String> {
    let mut fields = light.fields.clone();
    if let Some(translation) = light.get_field("Translation") {
        fields.insert("Translation".into(), scale_translation(translation)?);
    }
    fields.insert("Num Extra Data List".into(), NifValue::UInt(0));
    fields.insert("Extra Data List".into(), NifValue::Array(Vec::new()));
    fields.insert("Controller".into(), NifValue::Ref(-1));
    if let Some(NifValue::Float(dimmer)) = fields.get_mut("Dimmer") {
        *dimmer /= 100.0;
    }
    if let Some(NifValue::Struct(color)) = fields.get_mut("Specular Color") {
        if let Some(NifValue::Float(radius)) = color.get_mut("r") {
            *radius *= 69.99125;
        }
    }
    Ok(fields)
}

fn scale_translation(value: &NifValue) -> Result<NifValue, String> {
    const SCALE: f64 = 69.99125;
    match value {
        NifValue::Vec3(v) => Ok(NifValue::Vec3(v.map(|v| v * SCALE as f32))),
        NifValue::Struct(fields) => {
            let mut fields = fields.clone();
            for key in ["x", "y", "z"] {
                match fields.get_mut(key) {
                    Some(NifValue::Float(value)) if value.is_finite() => *value *= SCALE,
                    _ => return Err("invalid weapon translation".into()),
                }
            }
            Ok(NifValue::Struct(fields))
        }
        _ => Err("invalid weapon translation representation".into()),
    }
}

fn attach(nif: &mut NifFile, parent: usize, child: usize) {
    let block = &mut nif.blocks[parent];
    let mut children = match block.get_field("Children") {
        Some(NifValue::Array(v)) => v.clone(),
        _ => Vec::new(),
    };
    children.push(NifValue::Ref(child as i32));
    block.set_field("Num Children", NifValue::UInt(children.len() as u64));
    block.set_field("Children", NifValue::Array(children));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    #[ignore = "requires extracted Starfield assets"]
    fn real_weapon_receivers_keep_connectors_and_animated_nodes() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = tempfile::tempdir().unwrap();
        for (index, model) in [
            "weapons/bullpup/bullpupdummyreceiver.nif",
            "weapons/stingerpistol/stinger.nif",
            "weapons/shotty/shotty.nif",
        ]
        .iter()
        .enumerate()
        {
            let source_path = repo.join("extracted/starfield/meshes").join(model);
            let output = dir.path().join(format!("weapon{index}.nif"));
            let source = NifFile::load(source_path.clone()).unwrap();
            let opts = crate::sf_convert::SfConvertOptions {
                geometries_root: repo.join("extracted/starfield/geometries"),
                material_path_rewriter: None,
                target_skeleton: None,
                translation_maps_dir: None,
                weapon_role: Some("gun".into()),
                cloth_companions: Vec::new(),
                animation: None,
                weapon_animation: None,
            };
            crate::sf_convert::convert_starfield_nif(&source_path, &output, &opts).unwrap();
            let converted = NifFile::load(output).unwrap();
            for kind in ["BSConnectPoint::Parents", "BSConnectPoint::Children"] {
                assert_eq!(
                    source.find_blocks(kind).len(),
                    converted.find_blocks(kind).len(),
                    "{model} {kind}"
                );
            }
            let root = source.header.footer_roots.first().map_or(0, |id| *id as usize);
            let plan = crate::sf_weapon_nodes::sf_weapon_bone_plan(&source, root, Some(&source_path), None);
            let rename = plan.renames();
            let moved: Vec<&str> = plan.followers.iter().map(|f| f.node.as_str())
                .chain(plan.bones.iter().filter(|b| b.parent.is_some()).map(|b| b.node.as_str()))
                .collect();
            for original in source.find_blocks("NiNode") {
                let node = &source.blocks[original];
                let renamed = match node.get_field("Name") {
                    Some(NifValue::String(name)) => crate::sf_weapon_nodes::renamed(&rename, name)
                        .map(|bone| NifValue::String(bone.to_string())),
                    _ => None,
                };
                let name = renamed.as_ref().or(node.get_field("Name"));
                let target = converted
                    .find_blocks("NiNode")
                    .into_iter()
                    .map(|id| &converted.blocks[id])
                    .find(|block| block.get_field("Name") == name)
                    .unwrap_or_else(|| panic!("{model} lost node {name:?}"));
                let moved_node = matches!(node.get_field("Name"), Some(NifValue::String(n)) if moved.iter().any(|m| m.eq_ignore_ascii_case(n)));
                if let (Some(translation), false) = (node.get_field("Translation"), moved_node) {
                    let mut expected = node.clone();
                    expected.set_field("Translation", scale_translation(translation).unwrap());
                    let expected = crate::skeleton_repose::local_of(&expected);
                    let actual = crate::skeleton_repose::local_of(target);
                    for axis in 0..3 {
                        assert!((expected[axis][3] - actual[axis][3]).abs() < 0.0001);
                    }
                }
            }
            if index == 0 {
                assert!(converted.find_blocks("BSTriShape").is_empty());
                let physics = converted.find_blocks("bhkPhysicsSystem");
                assert_eq!(
                    physics.len(),
                    1,
                    "geometry-free receiver must retain physics"
                );
                let blob = crate::cloth::byte_array_to_bytes(
                    converted.blocks[physics[0]]
                        .get_field("Binary Data")
                        .unwrap(),
                )
                .unwrap();
                let metadata =
                    crate::fo76_collision::SourceCollisionContext::new(&blob).body_metadata(0);
                assert_eq!(metadata.layer, Some(5));
                let context = havok_native::collision::SourcePhysicsSystemContext::new(&blob);
                let summary = context.collision_summary().unwrap();
                let summary: serde_json::Value = serde_json::from_str(&summary).unwrap();
                let body = &summary["bodies"][0];
                assert_eq!(body["layer"], 5);
                assert_eq!(body["flags"], 128);
                assert_eq!(body["motion_id"], 0);
                assert!((body["inverse_mass"].as_f64().unwrap() - 1.0 / 3.0).abs() < 1e-6);
            } else {
                assert!(!converted.find_blocks("BSTriShape").is_empty());
            }
        }
    }
}
