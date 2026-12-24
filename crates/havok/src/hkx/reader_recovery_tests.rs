use super::*;

fn member<'a>(members: &'a [HkxMember], name: &str) -> &'a HkxValue {
    &members
        .iter()
        .find(|member| member.name == name)
        .unwrap()
        .value
}

#[test]
fn recovery_layouts_are_gated_by_source_version_and_signature() {
    for (class, signature, field, source_offset, target_offset, source_value, target_value) in [
        (
            "hkbPoseMatchingGenerator",
            SKYRIM_POSE_MATCHING_GENERATOR_SIGNATURE,
            "blendSpeed",
            176,
            240,
            HkxValue::F32(1.25),
            HkxValue::F32(2.5),
        ),
        (
            "hkbGetUpModifier",
            SKYRIM_GET_UP_MODIFIER_SIGNATURE,
            "duration",
            96,
            112,
            HkxValue::F32(1.25),
            HkxValue::F32(2.5),
        ),
        (
            "hkbEventDrivenModifier",
            SKYRIM_EVENT_DRIVEN_MODIFIER_SIGNATURE,
            "activateEventId",
            88,
            96,
            HkxValue::I32(42),
            HkxValue::I32(77),
        ),
        (
            "hkbPoweredRagdollControlsModifier",
            SKYRIM_POWERED_RAGDOLL_CONTROLS_SIGNATURE,
            "bones",
            112,
            128,
            HkxValue::Pointer(Some(1)),
            HkxValue::Pointer(Some(2)),
        ),
        (
            "hkbRigidBodyRagdollControlsModifier",
            SKYRIM_RIGID_BODY_RAGDOLL_CONTROLS_SIGNATURE,
            "bones",
            144,
            160,
            HkxValue::Pointer(Some(1)),
            HkxValue::Pointer(Some(2)),
        ),
        (
            "hkbKeyframeBonesModifier",
            SKYRIM_KEYFRAME_BONES_MODIFIER_SIGNATURE,
            "keyframedBonesList",
            96,
            104,
            HkxValue::Pointer(Some(1)),
            HkxValue::Pointer(Some(2)),
        ),
    ] {
        let mut data = vec![0u8; 512];
        let mut global_fixups = HashMap::new();
        for (offset, value) in [
            (source_offset, &source_value),
            (target_offset, &target_value),
        ] {
            match value {
                HkxValue::F32(value) => {
                    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes())
                }
                HkxValue::I32(value) => {
                    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes())
                }
                HkxValue::Pointer(Some(index)) => {
                    global_fixups.insert(offset, 256 + index * 64);
                }
                _ => unreachable!(),
            }
        }
        if class.contains("RagdollControls") {
            let offset = if class == "hkbPoweredRagdollControlsModifier" {
                152
            } else {
                168
            };
            data[offset..offset + 4].copy_from_slice(&0.75f32.to_le_bytes());
        }
        let section = SectionHeader {
            name: "__data__".into(),
            offset: 0,
            data1: data.len(),
            data2: data.len(),
            data3: data.len(),
            exports: data.len(),
            imports: data.len(),
            end: data.len(),
        };
        let empty = HashMap::new();
        let object_indices = HashMap::from([(320, 1), (384, 2)]);
        for (version, actual_signature, source) in [
            ("hk_2010.2.0-r1", signature, true),
            ("hk_2010.2.0-r1", signature ^ 1, false),
            ("hk_2014.1.0-r1", signature, false),
        ] {
            let signatures = HashMap::from([(0, actual_signature)]);
            let context = ReadContext {
                data: &data,
                data_section: &section,
                contents_version: version,
                local_fixups: &empty,
                global_fixups: &global_fixups,
                object_index_by_offset: &object_indices,
                object_signature_by_offset: &signatures,
                struct_strides: Default::default(),
            };
            let values = read_members(
                &mut DescriptorRegistry::for_contents_version(version),
                &context,
                0,
                class,
                0,
                &mut Vec::new(),
                &mut Vec::new(),
            )
            .unwrap();
            assert_eq!(
                member(&values, field),
                if source { &source_value } else { &target_value },
                "{class} {version} {actual_signature:x}"
            );
            if class.contains("RagdollControls") {
                assert_eq!(
                    member(&values, "animationBlendFraction"),
                    &HkxValue::F32(if source { 0.0 } else { 0.75 })
                );
            }
        }
    }
}
