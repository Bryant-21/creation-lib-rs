// Packfile builder for `hknpCapsuleShape`. A capsule is a full convex polytope: 8 vertices forming a thin box along
// the axis, plus endpoints `m_a` / `m_b`. FO76 stores the physical radius in `m_a.w` and the core radius in
// `convexRadius`; FO4 sets both endpoint W lanes to 1.0. The hull matches `convert::fo76::capsule_hull_from_endpoints`.
// The template is a single-body sphere packfile whose `hknpSphereShape` is morphed into a capsule.

use crate::math::cross;
use super::compressed_mesh::BuildOptions;
use super::polytope::SourcePolytopeShape;
use super::sphere::build_fo4_sphere_collision;
use crate::error::{HavokError, HavokResult};
use crate::hkx::model::{HkxFile, HkxMember, HkxObject};
use crate::hkx::types::HkxValue;

/// `hknpCapsuleShape::CAPSULE_FLAGS` as vanilla FO4 writes it: POLYTOPE_FLAGS | USE_SMALL_FACE_INDICES |
/// USE_NORMAL_TO_FIND_SUPPORT_PLANE | SUPPORTS_COLLISIONS_WITH_INTERIOR_TRIANGLES = 0x1C3.
const CAPSULE_FLAGS: u64 = 451;

#[derive(Debug, Clone, PartialEq)]
pub struct SourceCapsuleShape {
    pub a: [f32; 4],
    pub b: [f32; 4],
    pub convex_radius: f32,
    pub hull: SourcePolytopeShape,
}

impl SourceCapsuleShape {
    pub fn validate(&self) -> HavokResult<()> {
        if !self.a.iter().all(|value| value.is_finite())
            || !self.b.iter().all(|value| value.is_finite())
        {
            return Err(HavokError::InvalidInput(
                "source capsule has non-finite endpoints".to_string(),
            ));
        }
        if self.a[3] <= 0.0
            || !self.convex_radius.is_finite()
            || self.convex_radius < 0.0
            || self.convex_radius > self.a[3]
        {
            return Err(HavokError::InvalidInput(format!(
                "source capsule has invalid physical/core radii {}/{}",
                self.a[3], self.convex_radius
            )));
        }
        self.hull.validate()
    }
}

/// `a` / `b` are the axis endpoints in Havok space (NIF / havok_scale); `a.w` is the physical radius and
/// `convex_radius` is the source's inherited core radius. `position` is the body world position, which the per-body
/// merge patches for multi-body systems.
pub fn build_fo4_capsule_collision(
    a: [f32; 4],
    b: [f32; 4],
    convex_radius: f32,
    position: [f32; 3],
    opts: &BuildOptions,
) -> HavokResult<Vec<u8>> {
    let (vertices, planes, faces, indices) =
        capsule_hull(a, b, convex_radius).ok_or_else(|| {
            HavokError::InvalidInput(
                "degenerate capsule: |a.w| <= convexRadius or zero-length axis".to_string(),
            )
        })?;
    build_fo4_capsule_from_values(
        a,
        b,
        convex_radius,
        vertices,
        planes,
        faces,
        indices,
        position,
        opts,
    )
}

pub fn build_fo4_source_capsule_collision(
    shape: &SourceCapsuleShape,
    position: [f32; 3],
    opts: &BuildOptions,
) -> HavokResult<Vec<u8>> {
    shape.validate()?;
    const FLT_MIN: f32 = -3.402_823_5e38;
    let vertices = shape
        .hull
        .vertices
        .iter()
        .enumerate()
        .map(|(index, vertex)| {
            HkxValue::F32List(vec![
                vertex[0],
                vertex[1],
                vertex[2],
                f32::from_bits(0x3F00_0000u32.wrapping_add(index as u32)),
            ])
        })
        .collect();
    let mut planes = shape
        .hull
        .planes
        .iter()
        .map(|plane| HkxValue::F32List(plane.to_vec()))
        .collect::<Vec<_>>();
    while planes.len() < 8 {
        planes.push(HkxValue::F32List(vec![0.0, 0.0, 0.0, FLT_MIN]));
    }
    let faces = shape
        .hull
        .faces
        .iter()
        .map(|&(first_index, num_indices, min_half_angle)| {
            HkxValue::Object(vec![
                HkxMember {
                    name: "firstIndex".to_string(),
                    value: HkxValue::U16(first_index),
                },
                HkxMember {
                    name: "numIndices".to_string(),
                    value: HkxValue::U8(num_indices),
                },
                HkxMember {
                    name: "minHalfAngle".to_string(),
                    value: HkxValue::U8(min_half_angle),
                },
            ])
        })
        .collect();
    let indices = shape
        .hull
        .indices
        .iter()
        .copied()
        .map(HkxValue::U8)
        .collect();
    build_fo4_capsule_from_values(
        shape.a,
        shape.b,
        shape.convex_radius,
        vertices,
        planes,
        faces,
        indices,
        position,
        opts,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_fo4_capsule_from_values(
    a: [f32; 4],
    b: [f32; 4],
    convex_radius: f32,
    vertices: Vec<HkxValue>,
    planes: Vec<HkxValue>,
    faces: Vec<HkxValue>,
    indices: Vec<HkxValue>,
    position: [f32; 3],
    opts: &BuildOptions,
) -> HavokResult<Vec<u8>> {
    // Radius is irrelevant (the shape is replaced) but must stay positive so the template build accepts it.
    let template_radius = a[3].abs().max(convex_radius).max(0.01);
    let template = build_fo4_sphere_collision(template_radius, position, opts)?;
    let file = HkxFile::read(&template)?;
    let mut objects: Vec<HkxObject> = file.objects().to_vec();

    let shape_idx = objects
        .iter()
        .position(|o| o.class_name == "hknpSphereShape")
        .ok_or_else(|| {
            HavokError::InvalidInput("sphere template missing hknpSphereShape".to_string())
        })?;

    let shape = &mut objects[shape_idx];
    shape.class_name = "hknpCapsuleShape".to_string();
    // Keeps the base members decoded from the sphere's packed flags word; only the capsule flags change.
    set_int_preserving(&mut shape.members, "flags", CAPSULE_FLAGS);
    set_value(
        &mut shape.members,
        "convexRadius",
        HkxValue::F32(convex_radius),
    );
    set_value(&mut shape.members, "properties", HkxValue::Pointer(None));
    set_value(&mut shape.members, "vertices", HkxValue::Array(vertices));
    set_value(&mut shape.members, "planes", HkxValue::Array(planes));
    set_value(&mut shape.members, "faces", HkxValue::Array(faces));
    set_value(&mut shape.members, "indices", HkxValue::Array(indices));
    let mut target_a = a;
    let mut target_b = b;
    target_a[3] = 1.0;
    target_b[3] = 1.0;
    set_value(
        &mut shape.members,
        "a",
        HkxValue::F32List(target_a.to_vec()),
    );
    set_value(
        &mut shape.members,
        "b",
        HkxValue::F32List(target_b.to_vec()),
    );

    let hkx = HkxFile::from_tagxml(11, "hk_2014.1.0-r1", objects);
    Ok(hkx.save())
}

fn set_value(members: &mut Vec<HkxMember>, name: &str, value: HkxValue) {
    if let Some(member) = members.iter_mut().find(|m| m.name == name) {
        member.value = value;
    } else {
        members.push(HkxMember {
            name: name.to_string(),
            value,
        });
    }
}

/// Keeps the descriptor-decoded width so the writer re-packs `flags` at the size the reader saw.
fn set_int_preserving(members: &mut [HkxMember], name: &str, value: u64) {
    if let Some(member) = members.iter_mut().find(|m| m.name == name) {
        member.value = match &member.value {
            HkxValue::U8(_) => HkxValue::U8(value as u8),
            HkxValue::I8(_) => HkxValue::I8(value as i8),
            HkxValue::U16(_) => HkxValue::U16(value as u16),
            HkxValue::I16(_) => HkxValue::I16(value as i16),
            HkxValue::I32(_) => HkxValue::I32(value as i32),
            HkxValue::U64(_) => HkxValue::U64(value),
            _ => HkxValue::U32(value as u32),
        };
    }
}

/// A capsule as vanilla FO4 authors it (endpoints in Havok space, `radius` = convexRadius). The hull is a thin box
/// around the axis, `radius / 99` thick.
pub fn fo4_capsule(a: [f32; 3], b: [f32; 3], radius: f32) -> Option<SourceCapsuleShape> {
    let w = radius + radius / 99.0;
    let (a, b) = ([a[0], a[1], a[2], w], [b[0], b[1], b[2], w]);
    let convex_radius = radius;
    let (vertices, planes, faces, indices) = capsule_hull(a, b, convex_radius)?;
    let vec4 = |value: &HkxValue| match value {
        HkxValue::F32List(l) => [l[0], l[1], l[2], l[3]],
        _ => unreachable!("capsule_hull emits F32List vectors"),
    };
    let face = |value: &HkxValue| match value {
        HkxValue::Object(m) => match (&m[0].value, &m[1].value, &m[2].value) {
            (HkxValue::U16(f), HkxValue::U8(n), HkxValue::U8(h)) => (*f, *n, *h),
            _ => unreachable!("capsule_hull face layout"),
        },
        _ => unreachable!("capsule_hull emits face objects"),
    };
    let shape = SourceCapsuleShape {
        a,
        b,
        convex_radius,
        hull: SourcePolytopeShape {
            material_crc: None,
            vertices: vertices.iter().map(|v| {
                let v = vec4(v);
                [v[0], v[1], v[2]]
            }).collect(),
            planes: planes.iter().map(vec4).collect(),
            faces: faces.iter().map(face).collect(),
            indices: indices.iter().map(|i| match i {
                HkxValue::U8(i) => *i,
                _ => unreachable!("capsule_hull emits u8 indices"),
            }).collect(),
            convex_radius,
            mass_properties: None,
        },
    };
    shape.validate().ok()?;
    Some(shape)
}

/// 8-vertex convex hull for a capsule axis `a`-`b` rounded by `convex_radius`. Ported verbatim from
/// `convert::fo76::capsule_hull_from_endpoints`. `None` for a degenerate capsule (axis half-extent <= 1e-7).
fn capsule_hull(
    a: [f32; 4],
    b: [f32; 4],
    convex_radius: f32,
) -> Option<(Vec<HkxValue>, Vec<HkxValue>, Vec<HkxValue>, Vec<HkxValue>)> {
    const FLT_MIN: f32 = -3.402_823_5e38;
    const FACE_INDICES: [u8; 24] = [
        2, 6, 4, 0, 1, 5, 7, 3, 1, 0, 4, 5, 7, 6, 2, 3, 3, 2, 0, 1, 7, 5, 4, 6,
    ];

    let half = (a[3].abs() - convex_radius).abs();
    if half <= 1e-7 {
        return None;
    }

    let start = [b[0], b[1], b[2]];
    let end = [a[0], a[1], a[2]];
    let axis = normalize3(sub3(end, start))?;
    let xy_len = (axis[0] * axis[0] + axis[1] * axis[1]).sqrt();
    let side = if xy_len > 1e-7 {
        [axis[1] / xy_len, -axis[0] / xy_len, 0.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let up = normalize3(cross(side, axis))?;
    let p0 = sub3(start, scale3(axis, half));
    let p1 = add3(end, scale3(axis, half));

    let vertices = [
        add3(add3(p0, scale3(side, half)), scale3(up, half)),
        add3(add3(p1, scale3(side, half)), scale3(up, half)),
        add3(sub3(p0, scale3(side, half)), scale3(up, half)),
        add3(sub3(p1, scale3(side, half)), scale3(up, half)),
        sub3(add3(p0, scale3(side, half)), scale3(up, half)),
        sub3(add3(p1, scale3(side, half)), scale3(up, half)),
        sub3(sub3(p0, scale3(side, half)), scale3(up, half)),
        sub3(sub3(p1, scale3(side, half)), scale3(up, half)),
    ]
    .into_iter()
    .map(|v| HkxValue::F32List(vec![v[0], v[1], v[2], 0.5]))
    .collect();

    let plane_specs = [
        (scale3(axis, -1.0), p0),
        (axis, p1),
        (side, add3(p0, scale3(side, half))),
        (scale3(side, -1.0), sub3(p0, scale3(side, half))),
        (up, add3(p0, scale3(up, half))),
        (scale3(up, -1.0), sub3(p0, scale3(up, half))),
    ];
    let mut planes: Vec<HkxValue> = plane_specs
        .into_iter()
        .map(|(normal, point)| {
            HkxValue::F32List(vec![normal[0], normal[1], normal[2], -dot3(normal, point)])
        })
        .collect();
    planes.push(HkxValue::F32List(vec![0.0, 0.0, 0.0, FLT_MIN]));
    planes.push(HkxValue::F32List(vec![0.0, 0.0, 0.0, FLT_MIN]));

    let faces = (0..6)
        .map(|i| {
            HkxValue::Object(vec![
                HkxMember {
                    name: "firstIndex".to_string(),
                    value: HkxValue::U16((i * 4) as u16),
                },
                HkxMember {
                    name: "numIndices".to_string(),
                    value: HkxValue::U8(4),
                },
                HkxMember {
                    name: "minHalfAngle".to_string(),
                    value: HkxValue::U8(4),
                },
            ])
        })
        .collect();
    let indices = FACE_INDICES.into_iter().map(HkxValue::U8).collect();

    Some((vertices, planes, faces, indices))
}

fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn scale3(v: [f32; 3], s: f32) -> [f32; 3] {
    [v[0] * s, v[1] * s, v[2] * s]
}
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn normalize3(v: [f32; 3]) -> Option<[f32; 3]> {
    let len = dot3(v, v).sqrt();
    if len <= 1e-7 {
        None
    } else {
        Some(scale3(v, 1.0 / len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn z_capsule() -> Vec<u8> {
        let a = [0.0, 0.0, 0.5, 0.0505];
        let b = [0.0, 0.0, 0.0, 1.0];
        build_fo4_capsule_collision(a, b, 0.05, [0.0, 0.0, 0.0], &BuildOptions::default())
            .expect("build capsule")
    }

    #[test]
    fn capsule_build_parse_and_rejection() {
        let blob = z_capsule();
        let file = HkxFile::read(&blob).expect("parse capsule packfile");
        let classes: Vec<&str> = file
            .objects()
            .iter()
            .map(|o| o.class_name.as_str())
            .collect();
        assert!(
            classes.contains(&"hknpCapsuleShape"),
            "expected hknpCapsuleShape, got {classes:?}"
        );
        assert!(
            !classes.contains(&"hknpSphereShape"),
            "sphere template shape must be fully morphed away"
        );
        assert!(classes.contains(&"hknpPhysicsSystemData"));
        let blob = z_capsule();
        let file = HkxFile::read(&blob).expect("parse");
        let shape = file
            .objects()
            .iter()
            .find(|o| o.class_name == "hknpCapsuleShape")
            .expect("capsule shape present");

        let member = |name: &str| {
            shape
                .members
                .iter()
                .find(|m| m.name == name)
                .map(|m| &m.value)
        };

        match member("a").expect("a member") {
            HkxValue::F32List(v) => {
                assert!((v[2] - 0.5).abs() < 1e-5, "a.z");
                assert!((v[3] - 1.0).abs() < 1e-5, "a.w target marker");
            }
            other => panic!("a not F32List: {other:?}"),
        }
        match member("convexRadius").expect("convexRadius") {
            HkxValue::F32(r) => assert!((r - 0.05).abs() < 1e-6),
            other => panic!("convexRadius not F32: {other:?}"),
        }
        match member("vertices").expect("vertices") {
            HkxValue::Array(v) => assert_eq!(v.len(), 8),
            other => panic!("vertices: {other:?}"),
        }
        match member("planes").expect("planes") {
            HkxValue::Array(v) => assert_eq!(v.len(), 8),
            other => panic!("planes: {other:?}"),
        }
        match member("faces").expect("faces") {
            HkxValue::Array(v) => assert_eq!(v.len(), 6),
            other => panic!("faces: {other:?}"),
        }
        match member("indices").expect("indices") {
            HkxValue::Array(v) => assert_eq!(v.len(), 24),
            other => panic!("indices: {other:?}"),
        }
        let blob = z_capsule();
        let file = HkxFile::read(&blob).expect("parse 1");
        let objects = file.objects().to_vec();
        let resaved = HkxFile::from_tagxml(11, "hk_2014.1.0-r1", objects).save();
        let file2 = HkxFile::read(&resaved).expect("parse 2");
        assert!(
            file2
                .objects()
                .iter()
                .any(|o| o.class_name == "hknpCapsuleShape")
        );
        // |a.w| - convexRadius == 0 -> no hull.
        let a = [0.0, 0.0, 0.5, 0.05];
        let b = [0.0, 0.0, 0.0, 0.05];
        let err = build_fo4_capsule_collision(a, b, 0.05, [0.0; 3], &BuildOptions::default())
            .unwrap_err();
        assert!(matches!(err, HavokError::InvalidInput(_)));
    }
}
