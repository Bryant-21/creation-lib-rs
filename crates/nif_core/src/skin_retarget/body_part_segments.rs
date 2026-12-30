//! FO4 finds a body part by segment number (`GeometrySegmentIndex` in the human body part data). VATS highlights that
//! segment, and its visible share goes into the hit chance. The source games cut their skins by bone limit or not at all.

use super::{SkinnedShape, triangles, vertex_views};
use crate::model::NifFile;
use crate::skin::segment::SegmentSpec;
use crate::skin::{triangle_value, write_segment_specs};

const SEGMENTS: usize = 7;
const HEAD: usize = 1;
const RIGHT_ARM: usize = 2;
const TORSO: usize = 3;
const LEFT_ARM: usize = 4;
const RIGHT_LEG: usize = 5;
const LEFT_LEG: usize = 6;

/// Vanilla bodies keep shoulders and collars with the torso.
fn segment_of(bone: &str) -> usize {
    match bone.split_once('_') {
        _ if bone.contains("collarbone") => TORSO,
        Some(("rarm", _)) => RIGHT_ARM,
        Some(("larm", _)) => LEFT_ARM,
        Some(("rleg", _)) => RIGHT_LEG,
        Some(("lleg", _)) => LEFT_LEG,
        _ if bone.starts_with("head") => HEAD,
        _ => TORSO,
    }
}

pub(super) fn split_by_body_part(nif: &mut NifFile, shape: &SkinnedShape) {
    if nif.blocks[shape.shape].type_name != "BSSubIndexTriShape" {
        return;
    }
    let views = vertex_views(nif, shape.shape);
    let mut parts: [Vec<[usize; 3]>; SEGMENTS] = Default::default();
    for triangle in triangles(&nif.blocks[shape.shape]) {
        let mut weights = [0.0; SEGMENTS];
        for &(bone, weight) in triangle.iter().filter_map(|&v| views.get(v)).flat_map(|v| &v.bones) {
            weights[shape.bones.get(bone).map_or(TORSO, |name| segment_of(name))] += weight;
        }
        let part = (0..SEGMENTS).fold(TORSO, |best, part| if weights[part] > weights[best] { part } else { best });
        parts[part].push(triangle);
    }
    let mut start = 0;
    let specs: Vec<SegmentSpec> = parts
        .iter()
        .enumerate()
        .map(|(index, part)| {
            let spec = SegmentSpec { triangle_start: start, triangle_count: part.len() as u32, user_index: index as u32 };
            start += spec.triangle_count;
            spec
        })
        .collect();
    let block = &mut nif.blocks[shape.shape];
    block.set_field("Triangles", crate::model::NifValue::Array(parts.iter().flatten().map(|t| triangle_value(t.map(|v| v as u32))).collect()));
    write_segment_specs(block, start as usize, &specs);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NifValue;
    use crate::operations::access::structure;

    #[test]
    fn triangles_go_to_the_segment_of_the_limb_they_hang_on() {
        let bones = ["head", "rarm_forearm1_skin", "spine2", "larm_hand", "rleg_calf", "lleg_thigh", "larm_collarbone"];
        // Source order is mixed, as in a skin cut by bone limit.
        let order = [5, 0, 3, 6, 1, 4, 2];
        let mut nif = NifFile::new("fo4");
        let shape = nif.add_block("BSSubIndexTriShape", None);
        let block = &mut nif.blocks[shape];
        let vertices = (0..bones.len() * 3).map(|v| {
            structure([
                ("Bone Weights", NifValue::Array(vec![NifValue::Float(0.75), NifValue::Float(0.25)])),
                ("Bone Indices", NifValue::Array(vec![NifValue::UInt(v as u64 / 3), NifValue::UInt(2)])),
            ])
        });
        block.set_field("Vertex Data", NifValue::Array(vertices.collect()));
        block.set_field("Triangles", NifValue::Array(order.iter().map(|b| triangle_value([b * 3, b * 3 + 1, b * 3 + 2])).collect()));
        split_by_body_part(&mut nif, &SkinnedShape { shape, bones: bones.map(String::from).to_vec() });

        let block = &nif.blocks[shape];
        let Some(NifValue::Array(segments)) = block.get_field("Segment") else { panic!("segments") };
        let tris = triangles(block);
        let bones_in: Vec<Vec<usize>> = segments
            .iter()
            .map(|segment| {
                let NifValue::Struct(f) = segment else { panic!("segment") };
                let (start, count) = (f["Start Index"].as_i64() as usize / 3, f["Num Primitives"].as_i64() as usize);
                tris[start..start + count].iter().map(|t| t[0] / 3).collect()
            })
            .collect();
        assert_eq!(bones_in, [vec![], vec![0], vec![1], vec![6, 2], vec![3], vec![4], vec![5]]);
    }
}
