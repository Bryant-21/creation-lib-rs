use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use super::segment::SegmentSpec;
use super::source::{LegacySkinKind, parse_skin_chain};
use super::{ShapeGeometry, source_rig_influences, triangle_value, write_segment_specs};
use crate::model::{NifFile, NifValue};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatureBodyPartSegment {
    pub node: String,
    pub index: u8,
    pub source_partition: Option<u16>,
}

pub fn segment_source_creature_body(
    source: &NifFile,
    converted: &mut NifFile,
    segments: &[CreatureBodyPartSegment],
) -> Result<usize, String> {
    if segments.is_empty() {
        return Ok(0);
    }
    let mut indices = BTreeSet::new();
    for segment in segments {
        if segment.index == 32 || !indices.insert(segment.index) || segment.node.is_empty() {
            return Err("invalid creature body-part segment plan".to_string());
        }
    }
    let mut source_shapes = BTreeMap::<String, Vec<usize>>::new();
    for shape in &source.blocks {
        if parse_skin_chain(source, shape.block_id)
            .map_err(|error| error.to_string())?
            .is_some()
        {
            let Some(NifValue::String(name)) = shape.get_field("Name") else {
                return Err("source skinned shape has no name".to_string());
            };
            source_shapes
                .entry(name.clone())
                .or_default()
                .push(shape.block_id);
        }
    }
    let mut matches = HashMap::<String, usize>::new();
    let mut count = 0;
    for shape in &mut converted.blocks {
        if shape.type_name != "BSSubIndexTriShape"
            || !matches!(shape.get_field("Skin"), Some(NifValue::Ref(reference)) if *reference >= 0)
        {
            continue;
        }
        let Some(NifValue::String(name)) = shape.get_field("Name") else {
            continue;
        };
        let ordinal = matches.entry(name.clone()).or_default();
        let Some(source_shape_id) = source_shapes.get(name).and_then(|ids| ids.get(*ordinal))
        else {
            continue;
        };
        *ordinal += 1;
        let source_shape = source
            .get_block(*source_shape_id)
            .ok_or("source shape missing")?;
        let skin = parse_skin_chain(source, *source_shape_id)
            .map_err(|error| error.to_string())?
            .ok_or("source skin missing")?;
        let mut geometry = ShapeGeometry::from_shape(source, source_shape);
        geometry.complete_partition_geometry(source, source_shape, &skin);
        let mut original_triangles = geometry.triangles.clone();
        original_triangles.sort_unstable();
        let Some(NifValue::Array(converted_triangles)) = shape.get_field("Triangles") else {
            return Err("converted creature shape has no triangles".into());
        };
        let mut converted_triangles = converted_triangles
            .iter()
            .filter_map(super::triangle_from_value)
            .collect::<Vec<_>>();
        converted_triangles.sort_unstable();
        if original_triangles != converted_triangles {
            return Err("creature conversion changed triangle topology before segmentation".into());
        }
        let influences = source_rig_influences(&skin, geometry.positions.len(), super::partition_triangles_use_global_vertices(source, &skin))
            .ok_or("source body-part weights are invalid")?;
        let parents = source
            .blocks
            .iter()
            .flat_map(|block| match block.get_field("Children") {
                Some(NifValue::Array(children)) => children
                    .iter()
                    .filter_map(|value| match value {
                        NifValue::Ref(child) if *child >= 0 => {
                            Some((*child as usize, block.block_id))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect::<HashMap<_, _>>();
        let nearest = skin.bones.iter().map(|bone| {
            let mut current = source.blocks.iter().find(|block| matches!(block.get_field("Name"), Some(NifValue::String(name)) if name.eq_ignore_ascii_case(&bone.name))).map(|block| block.block_id);
            let mut visited = BTreeSet::new();
            while let Some(index) = current {
                if !visited.insert(index) { break; }
                let block = source.get_block(index)?;
                let Some(NifValue::String(name)) = block.get_field("Name") else { break };
                if let Some(segment) = segments.iter().find(|part| part.node.eq_ignore_ascii_case(name)) {
                    return Some(segment.index);
                }
                current = parents.get(&index).copied();
            }
            None
        }).collect::<Vec<_>>();
        let mut assignments = vec![None; geometry.triangles.len()];
        if skin.kind == LegacySkinKind::Armor {
            let mut lookup = HashMap::<[u32; 3], Vec<usize>>::new();
            for (index, triangle) in geometry.triangles.iter().enumerate() {
                lookup
                    .entry(super::sorted_triangle(*triangle))
                    .or_default()
                    .push(index);
            }
            let global = super::partition_triangles_use_global_vertices(source, &skin);
            for partition in &skin.partitions {
                let (source_partition, user_index) = match partition.body_part {
                    101..=113 => (partition.body_part - 100, 100),
                    201..=213 => (partition.body_part - 200, 101),
                    // Torso section of limb N (N * 1000): the limb's caps close the seam between the two, so the section
                    // stays on the torso. Split by bone weight, its neck or hip end went with the limb and opened a hole.
                    value if value % 1000 == 0 && (1..=13).contains(&(value / 1000)) => (0, 32),
                    value => (value, 32),
                };
                let matches = segments
                    .iter()
                    .filter(|segment| segment.source_partition == Some(source_partition))
                    .collect::<Vec<_>>();
                let [segment] = matches.as_slice() else {
                    continue;
                };
                // FNV/FO3 skin partitions are stored as strips, which the parser leaves as no triangles.
                if partition.triangles.is_empty() {
                    let vertices = partition.vertex_map.iter().copied().collect::<BTreeSet<_>>();
                    for (assigned, triangle) in assignments.iter_mut().zip(&geometry.triangles) {
                        if assigned.is_none()
                            && triangle.iter().all(|vertex| vertices.contains(vertex))
                        {
                            *assigned = Some((segment.index, user_index));
                        }
                    }
                    continue;
                }
                for triangle in &partition.triangles {
                    let triangle = if global {
                        Some(*triangle)
                    } else {
                        super::partition_triangle_to_global(*triangle, &partition.vertex_map)
                    };
                    if let Some(triangle) = triangle {
                        if let Some(candidates) = lookup.get(&super::sorted_triangle(triangle)) {
                            if let Some(index) = candidates
                                .iter()
                                .find(|index| assignments[**index].is_none())
                            {
                                assignments[*index] = Some((segment.index, user_index));
                            }
                        }
                    }
                }
            }
        }
        let mut groups = BTreeMap::<(u8, u32), Vec<[u32; 3]>>::new();
        for (triangle, assigned) in geometry.triangles.iter().zip(assignments) {
            let mut weights = BTreeMap::<u8, f32>::new();
            if assigned.is_none() {
                for vertex in triangle {
                    let influence = influences
                        .get(*vertex as usize)
                        .ok_or("source triangle vertex is out of range")?;
                    for (bone, weight) in &influence.slots {
                        *weights
                            .entry(nearest.get(*bone).copied().flatten().unwrap_or(32))
                            .or_default() += weight;
                    }
                }
            }
            let index = assigned
                .or_else(|| {
                    weights
                        .into_iter()
                        .max_by(|left, right| {
                            left.1
                                .total_cmp(&right.1)
                                .then_with(|| right.0.cmp(&left.0))
                        })
                        .map(|(index, _)| (index, 32))
                })
                .unwrap_or((32, 32));
            groups.entry(index).or_default().push(*triangle);
        }
        let max_index = segments
            .iter()
            .map(|segment| segment.index)
            .max()
            .unwrap_or(32)
            .max(32);
        let mut triangles = Vec::with_capacity(geometry.triangles.len());
        let mut specs = Vec::new();
        let has_caps = groups.keys().any(|(_, user_index)| *user_index >= 100);
        let mut children = Vec::new();
        for index in 0..=max_index {
            let start = triangles.len();
            let mut child_specs = Vec::new();
            for user_index in [32, 100, 101] {
                let group = groups.remove(&(index, user_index)).unwrap_or_default();
                if !group.is_empty() {
                    child_specs.push(SegmentSpec {
                        triangle_start: triangles.len() as u32,
                        triangle_count: group.len() as u32,
                        user_index,
                    });
                }
                triangles.extend(group);
            }
            specs.push(SegmentSpec {
                triangle_start: start as u32,
                triangle_count: (triangles.len() - start) as u32,
                user_index: u32::from(index),
            });
            children.push(child_specs);
        }
        shape.set_field(
            "Triangles",
            NifValue::Array(triangles.into_iter().map(triangle_value).collect()),
        );
        write_segment_specs(shape, geometry.triangles.len(), &specs);
        if has_caps {
            let bone_ids = (0..=max_index)
                .map(|index| {
                    segments.iter().find(|segment| segment.index == index).map_or(u32::MAX, |segment| {
                        materials_native::cdb::bethesda_crc32(segment.node.to_ascii_lowercase().as_bytes())
                    })
                })
                .collect::<Vec<_>>();
            write_meatcap_subsegments(shape, &children, &bone_ids)?;
        }
        count += 1;
    }
    let expected = source_shapes.values().map(Vec::len).sum::<usize>();
    if count != expected {
        return Err(format!(
            "creature segmentation matched {count} of {expected} source skins"
        ));
    }
    Ok(count)
}

fn write_meatcap_subsegments(
    shape: &mut crate::model::NifBlock,
    children: &[Vec<SegmentSpec>],
    bone_ids: &[u32],
) -> Result<(), String> {
    use indexmap::IndexMap;
    let Some(NifValue::Array(segments)) = shape.get_field_mut("Segment") else {
        return Err("missing parent segments".into());
    };
    let mut starts = Vec::new();
    let mut shared = Vec::new();
    let shared_entry = |user_index: u32, bone_id: u32| {
        NifValue::Struct(IndexMap::from([
            ("User Index".into(), NifValue::UInt(u64::from(user_index))),
            ("Bone ID".into(), NifValue::UInt(u64::from(bone_id))),
            ("Num Cut Offsets".into(), NifValue::UInt(0)),
            ("Cut Offsets".into(), NifValue::Array(Vec::new())),
        ]))
    };
    for (index, (parent, children)) in segments.iter_mut().zip(children).enumerate() {
        let NifValue::Struct(fields) = parent else {
            return Err("invalid parent segment".into());
        };
        let parent_index = shared.len() as u64;
        starts.push(NifValue::UInt(parent_index));
        shared.push(shared_entry(index as u32, u32::MAX));
        let mut parts = Vec::new();
        for child in children {
            parts.push(NifValue::Struct(IndexMap::from([
                (
                    "Start Index".into(),
                    NifValue::UInt(u64::from(child.triangle_start) * 3),
                ),
                (
                    "Num Primitives".into(),
                    NifValue::UInt(u64::from(child.triangle_count)),
                ),
                ("Parent Array Index".into(), NifValue::UInt(parent_index)),
                ("Unused".into(), NifValue::UInt(0)),
            ])));
            let bone_id = if child.user_index >= 100 { bone_ids[index] } else { u32::MAX };
            shared.push(shared_entry(child.user_index, bone_id));
        }
        fields.insert(
            "Num Sub Segments".into(),
            NifValue::UInt(parts.len() as u64),
        );
        fields.insert("Sub Segment".into(), NifValue::Array(parts));
    }
    let count = children.len() as u64;
    let total = shared.len() as u64;
    shape.set_field("Total Segments", NifValue::UInt(total));
    shape.set_field(
        "Segment Data",
        NifValue::Struct(IndexMap::from([
            ("Num Segments".into(), NifValue::UInt(count)),
            ("Total Segments".into(), NifValue::UInt(total)),
            ("Segment Starts".into(), NifValue::Array(starts)),
            ("Per Segment Data".into(), NifValue::Array(shared)),
            ("SSF File".into(), NifValue::String(String::new())),
        ])),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skin::{LegacySkinPolicy, convert_legacy_skin_for_games_with_policy};

    fn fixture() -> (NifFile, usize) {
        super::super::skin_space_tests::source_fixture(NifValue::Struct(indexmap::IndexMap::from(
            [
                ("Translation".to_string(), NifValue::Vec3([0.0; 3])),
                (
                    "Rotation".to_string(),
                    NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]),
                ),
                ("Scale".to_string(), NifValue::Float(1.0)),
            ],
        )))
    }

    fn converted(source: &NifFile) -> NifFile {
        let mut target = source.clone();
        convert_legacy_skin_for_games_with_policy(
            &mut target,
            None,
            "fnv",
            "fo4",
            None,
            0.0,
            LegacySkinPolicy::PreserveSourceRig,
        )
        .unwrap();
        target
    }

    fn nonempty_segment(target: &NifFile) -> usize {
        let shape = target
            .blocks
            .iter()
            .find(|block| block.type_name == "BSSubIndexTriShape")
            .unwrap();
        let Some(NifValue::Array(segments)) = shape.get_field("Segment") else {
            panic!("segments")
        };
        segments.iter().position(|value| matches!(value, NifValue::Struct(fields) if fields.get("Num Primitives").unwrap().as_i64() > 0)).unwrap()
    }

    #[test]
    fn source_bone_weights_select_limb_without_rebinding_vertices() {
        let (source, _) = fixture();
        let mut target = converted(&source);
        let before = target
            .blocks
            .iter()
            .find(|block| block.type_name == "BSSubIndexTriShape")
            .unwrap()
            .get_field("Vertex Data")
            .cloned();
        let plan = [CreatureBodyPartSegment {
            node: "Child".into(),
            index: 4,
            source_partition: None,
        }];
        assert_eq!(
            segment_source_creature_body(&source, &mut target, &plan).unwrap(),
            1
        );
        assert_eq!(nonempty_segment(&target), 4);
        assert_eq!(
            before,
            target
                .blocks
                .iter()
                .find(|block| block.type_name == "BSSubIndexTriShape")
                .unwrap()
                .get_field("Vertex Data")
                .cloned()
        );
    }

    #[test]
    fn dismember_instance_partition_overrides_weight_majority() {
        let (mut source, shape) = fixture();
        let skin_id = parse_skin_chain(&source, shape)
            .unwrap()
            .unwrap()
            .instance_block_id;
        let skin = &mut source.blocks[skin_id];
        skin.type_name = "BSDismemberSkinInstance".into();
        skin.set_field(
            "Partitions",
            NifValue::Array(vec![NifValue::Struct(indexmap::IndexMap::from([
                ("Body Part".to_string(), NifValue::UInt(3)),
                ("Part Flag".to_string(), NifValue::UInt(257)),
            ]))]),
        );
        assert_eq!(
            parse_skin_chain(&source, shape)
                .unwrap()
                .unwrap()
                .partitions[0]
                .body_part,
            3
        );
        let mut target = converted(&source);
        let plan = [
            CreatureBodyPartSegment {
                node: "Root".into(),
                index: 2,
                source_partition: Some(3),
            },
            CreatureBodyPartSegment {
                node: "Child".into(),
                index: 4,
                source_partition: None,
            },
        ];
        segment_source_creature_body(&source, &mut target, &plan).unwrap();
        assert_eq!(nonempty_segment(&target), 2);
    }

    #[test]
    fn strip_only_torso_cap_partition_becomes_hideable_cap_subsegment() {
        let (mut source, shape) = fixture();
        let skin_id = parse_skin_chain(&source, shape)
            .unwrap()
            .unwrap()
            .instance_block_id;
        let skin = &mut source.blocks[skin_id];
        skin.type_name = "BSDismemberSkinInstance".into();
        skin.set_field(
            "Partitions",
            NifValue::Array(vec![NifValue::Struct(indexmap::IndexMap::from([
                ("Body Part".to_string(), NifValue::UInt(203)),
                ("Part Flag".to_string(), NifValue::UInt(256)),
            ]))]),
        );
        let partition_block = source
            .blocks
            .iter_mut()
            .find(|block| block.type_name == "NiSkinPartition")
            .unwrap();
        let Some(NifValue::Array(partitions)) = partition_block.get_field_mut("Partitions") else {
            panic!("skin partition blocks")
        };
        for partition in partitions {
            if let NifValue::Struct(fields) = partition {
                fields.shift_remove("Triangles");
            }
        }
        let mut target = converted(&source);
        let plan = [CreatureBodyPartSegment {
            node: "Root".into(),
            index: 2,
            source_partition: Some(3),
        }];
        segment_source_creature_body(&source, &mut target, &plan).unwrap();
        let shape = target
            .blocks
            .iter()
            .find(|block| block.type_name == "BSSubIndexTriShape")
            .unwrap();
        let Some(NifValue::Struct(data)) = shape.get_field("Segment Data") else {
            panic!("segment data")
        };
        let Some(NifValue::Array(entries)) = data.get("Per Segment Data") else {
            panic!("per segment data")
        };
        let cap = entries
            .iter()
            .find_map(|entry| match entry {
                NifValue::Struct(fields) if fields["User Index"].as_i64() == 101 => {
                    Some(fields["Bone ID"].as_i64() as u32)
                }
                _ => None,
            })
            .expect("torso cap sub-segment");
        assert_eq!(cap, materials_native::cdb::bethesda_crc32(b"root"));
    }
}
