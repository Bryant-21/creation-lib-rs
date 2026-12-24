// Packfile builder for hknpSphereShape, mirroring pynifly's `pack_sphere`. Sphere packfiles have no
// hkRefCountedProperties or hknpShapeMassProperties; the radius lives in the inherited hknpShape::convexRadius. The
// shape bytes are hand-coded: the descriptor covers the hkRelArray header but not the four SIMD-padded support vectors
// after it, which `HkxFile::read` then `save` keeps as the inherited `vertices` rel-array. A lone `[Sphere]` in
// `build_fo4_multi_body_collision` still returns this raw blob.

use super::compressed_mesh::{
    BuildOptions, FixupBuilder, build_body_cinfo, build_body_props_with_raw, build_classnames,
    build_file_header, build_section_header, hkarray,
};
use crate::error::HavokResult;

const PF_SPHERE_CLASS_ENTRIES: &[(u32, &str)] = &[
    (0x33D42383, "hkClass"),
    (0xB0EFA719, "hkClassMember"),
    (0x8A3609CF, "hkClassEnum"),
    (0xCE6F8A6C, "hkClassEnumItem"),
    (0xB857718B, "hknpPhysicsSystemData"),
    (0x741E9012, "hknpSphereShape"),
];

/// Magic byte at `+0x10` (u32 little-endian).
/// Decodes as flags=0x0111 (IS_CONVEX_SHAPE | USE_SINGLE_POINT_MANIFOLD |
/// NO_GET_SHAPE_KEYS_ON_SPU), numShapeKeyBits=0, dispatchType=1.
const SPHERE_FLAGS_NSK_DISPATCH: u32 = 0x01000111;

/// `hkRelArray<hkVector4>` header at `+0x30`: four entries starting `0x10` bytes after the header.
const SPHERE_SUPPORT_ARRAY_HEADER: u32 = 0x00100004;

/// Sphere shape blob (0x80 bytes). `radius` lives in `hknpShape::convexRadius`
/// at offset 0x14; four identical support vectors follow the rel-array header.
fn build_sphere_shape_blob(radius: f32, user_data: u64) -> [u8; 0x80] {
    let mut buf = [0u8; 0x80];
    buf[0x10..0x14].copy_from_slice(&SPHERE_FLAGS_NSK_DISPATCH.to_le_bytes());
    buf[0x14..0x18].copy_from_slice(&radius.to_le_bytes());
    buf[0x18..0x20].copy_from_slice(&user_data.to_le_bytes());
    buf[0x30..0x34].copy_from_slice(&SPHERE_SUPPORT_ARRAY_HEADER.to_le_bytes());
    for offset in [0x40, 0x50, 0x60, 0x70] {
        buf[offset + 0x0C..offset + 0x10].copy_from_slice(&0.5f32.to_le_bytes());
    }
    buf
}

/// Patches the BodyCInfo position with the sphere center (Havok space): the first 12 bytes of the `position` Vector4 at
/// field offset 0x30.
fn patch_body_cinfo_position(body_cinfo: &mut [u8], position: [f32; 3]) {
    body_cinfo[0x30..0x34].copy_from_slice(&position[0].to_le_bytes());
    body_cinfo[0x34..0x38].copy_from_slice(&position[1].to_le_bytes());
    body_cinfo[0x38..0x3C].copy_from_slice(&position[2].to_le_bytes());
}

fn build_sphere_data_section(
    radius: f32,
    user_data: u64,
    name_offs: &std::collections::HashMap<String, usize>,
    material: &[u8],
    body_cinfo: &[u8],
) -> (Vec<u8>, FixupBuilder) {
    let mut fx = FixupBuilder::new();
    let mut data: Vec<u8> = Vec::new();

    macro_rules! rel {
        () => {
            data.len()
        };
    }
    macro_rules! write_bytes {
        ($b:expr) => {{
            let off = data.len();
            data.extend_from_slice($b);
            off
        }};
    }

    let psd_rel = rel!();
    fx.add_virtual(psd_rel, 0, *name_offs.get("hknpPhysicsSystemData").unwrap());

    write_bytes!(&hkarray(0)); // +0x00: hkReferencedObject (unused payload)
    let materials_off = write_bytes!(&hkarray(1)); // +0x10: materials
    write_bytes!(&hkarray(0)); // +0x20: motionProperties (static body)
    write_bytes!(&hkarray(0)); // +0x30: motionCinfos (static body)
    let body_cinfos_off = write_bytes!(&hkarray(1)); // +0x40: bodyCinfos
    write_bytes!(&hkarray(0)); // +0x50: constraintCinfos
    let referenced_off = write_bytes!(&hkarray(1)); // +0x60: referencedObjects
    write_bytes!(&[0u8; 16]); // +0x70: name (StringPtr) + padding
    debug_assert_eq!(rel!(), psd_rel + 0x80);

    let body_props_rel = rel!();
    write_bytes!(material);
    fx.add_local(materials_off, body_props_rel);

    let body_cinfo_rel = rel!();
    write_bytes!(body_cinfo);
    fx.add_local(body_cinfos_off, body_cinfo_rel);

    let shape_entry_rel = rel!();
    write_bytes!(&[0u8; 16]);
    fx.add_local(referenced_off, shape_entry_rel);

    let shape_rel = rel!();
    fx.add_virtual(shape_rel, 0, *name_offs.get("hknpSphereShape").unwrap());
    let shape_blob = build_sphere_shape_blob(radius, user_data);
    write_bytes!(&shape_blob);

    fx.add_global(body_cinfo_rel, 2, shape_rel); // bodyCinfo.shape pointer
    fx.add_global(shape_entry_rel, 2, shape_rel); // referencedObjects[0]

    (data, fx)
}

/// Packfile blob for a single sphere body, mirroring pynifly's `pack_sphere`: one static body with one material, a body
/// cinfo with position at the sphere center, and the hknpSphereShape. `position` is the sphere center in Havok space
/// (NIF / havok_scale).
pub fn build_fo4_sphere_collision(
    radius: f32,
    position: [f32; 3],
    opts: &BuildOptions,
) -> HavokResult<Vec<u8>> {
    build_fo4_sphere_collision_with_flags(radius, position, opts, 0, None, None)
}

pub(super) fn build_fo4_sphere_collision_with_flags(
    radius: f32,
    position: [f32; 3],
    opts: &BuildOptions,
    body_flags: i32,
    material_flags: Option<i32>,
    trigger_type: Option<u8>,
) -> HavokResult<Vec<u8>> {
    let (cn_data, name_offs) = build_classnames(PF_SPHERE_CLASS_ENTRIES);
    let cn_name_off = *name_offs
        .get("hknpPhysicsSystemData")
        .expect("hknpPhysicsSystemData must be in classnames");

    let mut body_cinfo = build_body_cinfo(opts.layer);
    patch_body_cinfo_position(&mut body_cinfo, position);
    body_cinfo[0x18..0x1c].copy_from_slice(&body_flags.to_le_bytes());

    let mut material = build_body_props_with_raw(
        opts.friction,
        opts.restitution,
        opts.body_props_raw.as_ref(),
    );
    if let Some(flags) = material_flags {
        material[0x0c..0x10].copy_from_slice(&flags.to_le_bytes());
    }
    if let Some(trigger_type) = trigger_type {
        material[0x10] = trigger_type;
    }
    let (obj_data, fx) = build_sphere_data_section(
        radius,
        opts.user_data.unwrap_or(0),
        &name_offs,
        &material,
        &body_cinfo,
    );

    let local_tbl = fx.build_local_table();
    let global_tbl = fx.build_global_table();
    let virt_tbl = fx.build_virtual_table();

    let mut data_section = obj_data;
    let obj_len = data_section.len();
    data_section.extend_from_slice(&local_tbl);
    data_section.extend_from_slice(&global_tbl);
    data_section.extend_from_slice(&virt_tbl);

    let cn_start = 0x100usize;
    let cn_end = cn_start + cn_data.len();
    let data_start = cn_end;

    let local_fix_abs = data_start + obj_len;
    let global_fix_abs = local_fix_abs + local_tbl.len();
    let virt_fix_abs = global_fix_abs + global_tbl.len();
    let data_end = virt_fix_abs + virt_tbl.len();

    let hdr = build_file_header(cn_name_off);
    let shdr0 = build_section_header(
        "__classnames__",
        cn_start,
        cn_start + cn_data.len(),
        cn_start + cn_data.len(),
        cn_start + cn_data.len(),
        cn_start + cn_data.len(),
    );
    let shdr1 = build_section_header("__types__", cn_end, cn_end, cn_end, cn_end, cn_end);
    let shdr2 = build_section_header(
        "__data__",
        data_start,
        local_fix_abs,
        global_fix_abs,
        virt_fix_abs,
        data_end,
    );

    let mut out = Vec::new();
    out.extend_from_slice(&hdr);
    out.extend_from_slice(&shdr0);
    out.extend_from_slice(&shdr1);
    out.extend_from_slice(&shdr2);
    debug_assert_eq!(out.len(), 0x100);
    out.extend_from_slice(&cn_data);
    out.extend_from_slice(&data_section);

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hkx::HkxFile;
    use crate::hkx::types::HkxValue;

    #[test]
    fn sphere_build_layout_and_material() {
        let blob = build_fo4_sphere_collision(0.75, [0.0, 0.0, 0.0], &BuildOptions::default())
            .expect("build sphere");
        // The hknpSphereShape virtual fixup locates the shape body; its convexRadius is at +0x14.
        let data_start =
            u32::from_le_bytes(blob[0xC0 + 0x14..0xC0 + 0x18].try_into().unwrap()) as usize;
        let virt_fix_rel =
            u32::from_le_bytes(blob[0xC0 + 0x20..0xC0 + 0x24].try_into().unwrap()) as usize;
        let exports_rel =
            u32::from_le_bytes(blob[0xC0 + 0x24..0xC0 + 0x28].try_into().unwrap()) as usize;
        let cn_section_start = 0x100usize;
        let mut pos = data_start + virt_fix_rel;
        let exports_abs = data_start + exports_rel;
        let mut shape_abs = None;
        while pos + 12 <= exports_abs {
            let obj_rel = u32::from_le_bytes(blob[pos..pos + 4].try_into().unwrap());
            if obj_rel == 0xFFFF_FFFF {
                break;
            }
            let sec_idx = u32::from_le_bytes(blob[pos + 4..pos + 8].try_into().unwrap());
            let name_off = u32::from_le_bytes(blob[pos + 8..pos + 12].try_into().unwrap());
            if sec_idx == 0 {
                let name_abs = cn_section_start + name_off as usize;
                let name_bytes: Vec<u8> = blob[name_abs..]
                    .iter()
                    .take_while(|&&b| b != 0)
                    .copied()
                    .collect();
                if name_bytes == b"hknpSphereShape" {
                    shape_abs = Some(data_start + obj_rel as usize);
                    break;
                }
            }
            pos += 12;
        }
        let shape_abs = shape_abs.expect("hknpSphereShape virtual fixup not found");
        let radius_bytes: [u8; 4] = blob[shape_abs + 0x14..shape_abs + 0x18].try_into().unwrap();
        let radius = f32::from_le_bytes(radius_bytes);
        assert!(
            (radius - 0.75).abs() < 1e-6,
            "expected radius 0.75 in convexRadius, got {radius}"
        );

        let support_header =
            u32::from_le_bytes(blob[shape_abs + 0x30..shape_abs + 0x34].try_into().unwrap());
        assert_eq!(support_header, SPHERE_SUPPORT_ARRAY_HEADER);
        for offset in [0x40, 0x50, 0x60, 0x70] {
            let support_w = f32::from_le_bytes(
                blob[shape_abs + offset + 0x0C..shape_abs + offset + 0x10]
                    .try_into()
                    .unwrap(),
            );
            assert!((support_w - 0.5).abs() < 1e-6);
        }
        let blob = build_fo4_sphere_collision(0.5, [1.0, 2.0, 3.0], &BuildOptions::default())
            .expect("build sphere");
        let file = HkxFile::read(&blob).expect("parse sphere packfile");
        let class_names: Vec<&str> = file
            .objects()
            .iter()
            .map(|o| o.class_name.as_str())
            .collect();
        assert!(class_names.contains(&"hknpPhysicsSystemData"));
        assert!(class_names.contains(&"hknpSphereShape"));
        let material_crc = 0x7DFC_D805;
        let opts = BuildOptions {
            user_data: Some(material_crc),
            ..BuildOptions::default()
        };
        let blob = build_fo4_sphere_collision(0.18173781, [0.0, 0.0, 0.17502968], &opts)
            .expect("build sphere");
        let file = HkxFile::read(&blob).expect("parse sphere packfile");
        let shape = file
            .objects()
            .iter()
            .find(|object| object.class_name == "hknpSphereShape")
            .expect("sphere shape");

        let user_data = shape
            .members
            .iter()
            .find(|member| member.name == "userData")
            .map(|member| &member.value);
        assert_eq!(user_data, Some(&HkxValue::U64(material_crc)));

        let vertices = shape
            .members
            .iter()
            .find(|member| member.name == "vertices")
            .and_then(|member| match &member.value {
                HkxValue::Array(values) => Some(values),
                _ => None,
            })
            .expect("sphere support vectors");
        assert_eq!(vertices.len(), 4);
        assert!(vertices.windows(2).all(|pair| pair[0] == pair[1]));
        assert_eq!(vertices[0], HkxValue::F32List(vec![0.0, 0.0, 0.0, 0.5]));
    }
}
