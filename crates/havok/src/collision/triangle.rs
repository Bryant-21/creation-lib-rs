use super::compressed_mesh::{BuildOptions, triangle_area_squared};
use super::polytope::{SourcePolytopeShape, build_fo4_source_polytope_collision};
use crate::error::{HavokError, HavokResult};
use crate::hkx::HkxFile;
use crate::hkx::types::HkxValue;

pub(super) fn validate(shape: &SourcePolytopeShape) -> HavokResult<()> {
    shape.validate()?;
    let has_area = |indices| triangle_area_squared(&shape.vertices, &indices)
        .is_some_and(|area| area.is_finite() && area > 0.0);
    if !(3..=4).contains(&shape.vertices.len()) || shape.planes.len() != 4
        || shape.faces.len() != 4 || shape.indices.len() != 8
        || !has_area([0, 1, 2]) || (shape.vertices.len() == 4 && !has_area([0, 2, 3]))
    {
        return Err(HavokError::InvalidInput("invalid source triangle or quad topology".into()));
    }
    Ok(())
}

pub(super) fn build(shape: &SourcePolytopeShape, opts: &BuildOptions) -> HavokResult<Vec<u8>> {
    validate(shape)?;
    let base = build_fo4_source_polytope_collision(shape, opts)?;
    let mut objects = HkxFile::read(&base)?.objects().to_vec();
    let triangle = objects.iter_mut().find(|obj| obj.class_name == "hknpConvexPolytopeShape")
        .ok_or_else(|| HavokError::InvalidInput("missing triangle base shape".into()))?;
    let quad = shape.vertices.len() == 4;
    triangle.class_name = "hknpTriangleShape".into();
    triangle.signature = 0x8A3E_9C0F;
    for member in &mut triangle.members {
        match (member.name.as_str(), &mut member.value) {
            ("flags", value) => *value = HkxValue::U16(0x09C3 | if quad { 0x1000 } else { 0 }),
            // The FO4 triangle stores ABC-A with support-point IDs 0,1,2,0.
            ("vertices", HkxValue::Array(vertices)) if !quad => vertices[3] = vertices[0].clone(),
            ("planes", HkxValue::Array(planes)) => planes.truncate(4),
            _ => {}
        }
    }
    Ok(HkxFile::from_tagxml(11, "hk_2014.1.0-r1", objects).save())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hkx::packfile::parse_packfile;

    #[test]
    fn triangle_and_quad_keep_fo4_inline_layout_and_support_ids() {
        for quad in [false, true] {
            let mut vertices = vec![[0., 0., 0.], [1., 0., 0.], [1., 1., 0.]];
            if quad { vertices.push([0., 1., 0.]); }
            let last = if quad { 3 } else { 0 };
            let shape = SourcePolytopeShape {
                material_crc: None,
                vertices, planes: vec![[0., 0., 1., 0.], [0., 0., -1., 0.], [0., 0., 1., 0.], [0., 0., 1., 0.]],
                faces: vec![(0, 4, 127), (4, 4, 127), (0, 4, 127), (0, 4, 127)],
                indices: vec![0, 1, 2, last, 2, 1, 0, last], convex_radius: 0.01, mass_properties: None,
            };
            let bytes = build(&shape, &BuildOptions::default()).unwrap();
            let pf = parse_packfile(&bytes).unwrap();
            let class = pf.classnames.iter().find(|c| c.name == "hknpTriangleShape").unwrap();
            assert_eq!(class.signature, 0x8A3E_9C0F);
            let offset = pf.virtual_fixups.iter().find(|f| f.classname_offset as usize == class.position).unwrap().source as usize;
            let base = pf.section("__data__").unwrap().offset + offset;
            let word = |at| u16::from_le_bytes(bytes[base + at..base + at + 2].try_into().unwrap());
            assert_eq!(word(0x10), if quad { 0x19c3 } else { 0x09c3 });
            for (at, count, start) in [(0x30, 4, 0x50), (0x40, 4, 0x90), (0x44, 4, 0xd0), (0x48, 8, 0xe0)] {
                assert_eq!(word(at), count);
                assert_eq!(at + usize::from(word(at + 2)), start);
            }
            assert_eq!(pf.virtual_fixups.iter().map(|f| f.source as usize).filter(|p| *p > offset).min(), Some(offset + 240));
            assert_eq!(&bytes[base + 0x8c..base + 0x90], &(0x3f00_0000u32 + u32::from(last)).to_le_bytes());
            let roundtrip = crate::collision::extract_direct_source_primitive_from_blob(&bytes, 0).unwrap();
            let Some(crate::collision::SourcePrimitiveShape::Triangle(actual)) = roundtrip else { panic!("triangle lost") };
            assert_eq!(actual.vertices, shape.vertices);
            assert_eq!(actual.convex_radius, shape.convex_radius);
            assert_eq!(actual.planes, shape.planes);
            assert_eq!(actual.indices, shape.indices);
        }
    }
}
