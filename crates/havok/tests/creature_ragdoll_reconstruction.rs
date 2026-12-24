use havok_native::convert::creature_ragdoll::{
    BoneMappingIr, ConstraintIr, ConstraintKindIr, ConvexHullIr, CreatureRagdollError,
    CreatureRagdollIr, HingeIr, LimitedHingeIr, MassPropertiesIr, PrismaticIr, QsTransformIr,
    RagdollLimitsIr, RagdollShapeIr, RigBoneIr, RigSkeletonIr, RigidBodyIr,
    extract_fo4_hknp_creature_ragdoll, fo4_biped_part, reconstruct_fo4_creature_ragdoll_packfile,
    reconstruct_fo4_embedded_creature_ragdoll, reconstruct_fo4_native_creature_ragdoll_packfile,
};
use havok_native::hkx::HkxFile;
use havok_native::hkx::model::HkxObject;
use havok_native::hkx::types::HkxValue;

// Ordered identities and parents decoded from Skyrim SE's actors/canine/character assets wolf/skeleton.hkx.
const WOLF_BONES: [(&str, Option<usize>); 50] = [
    ("NPC Root [Root]", None),
    ("Canine_COM", Some(0)),
    ("Canine_Pelvis", Some(1)),
    ("Canine_Spine1", Some(1)),
    ("Canine_Spine2", Some(3)),
    ("Canine_Spine3", Some(4)),
    ("Canine_Ribcage", Some(5)),
    ("Canine_Neck1", Some(6)),
    ("Canine_Neck2", Some(7)),
    ("Canine_Head", Some(8)),
    ("Canine_LFrontLegShoulderblade", Some(6)),
    ("Canine_RFrontLegShoulderblade", Some(6)),
    ("Canine_LFrontLeg1", Some(10)),
    ("Canine_RFrontLeg1", Some(11)),
    ("Canine_LBackLeg1", Some(2)),
    ("Canine_RBackLeg1", Some(2)),
    ("Canine_LFrontLeg2", Some(12)),
    ("Canine_RFrontLeg2", Some(13)),
    ("Canine_LBackLeg2", Some(14)),
    ("Canine_RBackLeg2", Some(15)),
    ("Canine_LFrontLegPalm", Some(16)),
    ("Canine_RFrontLegPalm", Some(17)),
    ("Canine_LBackLegPalm", Some(18)),
    ("Canine_RBackLegPalm", Some(19)),
    ("Canine_Tail1", Some(2)),
    ("Canine_Tail2", Some(24)),
    ("Canine_Tail3", Some(25)),
    ("Canine_LFrontLegToe", Some(20)),
    ("Canine_RFrontLegToe", Some(21)),
    ("Canine_LBackLegToe", Some(22)),
    ("Canine_RBackLegToe", Some(23)),
    ("Canine_JawBone", Some(9)),
    ("Canine_LEar_Wolf", Some(9)),
    ("Canine_REar_Wolf", Some(9)),
    ("Canine_LEar01", Some(9)),
    ("Canine_LEar02", Some(34)),
    ("Canine_REar01", Some(9)),
    ("Canine_REar02", Some(36)),
    ("Canine_Dog_LEyelid", Some(9)),
    ("Canine_Dog_REyelid", Some(9)),
    ("Canine_LEye", Some(9)),
    ("Canine_REye", Some(9)),
    ("Canine_FrontLip", Some(9)),
    ("Canine_Tongue01", Some(31)),
    ("Canine_Tongue02", Some(43)),
    ("Canine_Tongue03", Some(44)),
    ("Canine_LUpperLip", Some(9)),
    ("Canine_RUpperLip", Some(9)),
    ("Canine_Dog_LBrow", Some(9)),
    ("Canine_Dog_RBrow", Some(9)),
];

fn bone(name: &str, parent: Option<usize>) -> RigBoneIr {
    RigBoneIr {
        name: name.to_string(),
        parent,
        reference_pose: QsTransformIr::identity(),
        lock_translation: false,
    }
}

fn cube() -> RagdollShapeIr {
    RagdollShapeIr::ConvexHull(ConvexHullIr {
        vertices: vec![
            [-0.5, -0.5, -0.5],
            [-0.5, -0.5, 0.5],
            [-0.5, 0.5, -0.5],
            [-0.5, 0.5, 0.5],
            [0.5, -0.5, -0.5],
            [0.5, -0.5, 0.5],
            [0.5, 0.5, -0.5],
            [0.5, 0.5, 0.5],
        ],
        planes: vec![
            [1.0, 0.0, 0.0, -0.5],
            [-1.0, 0.0, 0.0, -0.5],
            [0.0, 1.0, 0.0, -0.5],
            [0.0, -1.0, 0.0, -0.5],
            [0.0, 0.0, 1.0, -0.5],
            [0.0, 0.0, -1.0, -0.5],
        ],
        convex_radius: 0.05,
    })
}

fn body(name: &str, ragdoll_bone: &str) -> RigidBodyIr {
    RigidBodyIr {
        name: name.to_string(),
        ragdoll_bone: ragdoll_bone.to_string(),
        shape: cube(),
        world_from_body: QsTransformIr::identity(),
        mass_properties: MassPropertiesIr {
            mass: 1.0,
            center_of_mass: [0.0; 3],
            inertia_diagonal: [0.2; 3],
        },
        friction: 0.5,
        restitution: 0.0,
        linear_damping: 0.1,
        angular_damping: 0.1,
        collision_filter_info: 0,
        biped_part: None,
    }
}

fn hinge(name: &str, body_a: &str, body_b: &str) -> ConstraintIr {
    ConstraintIr {
        name: name.to_string(),
        body_a: body_a.to_string(),
        body_b: body_b.to_string(),
        kind: ConstraintKindIr::LimitedHinge(LimitedHingeIr {
            frame_a: QsTransformIr::identity(),
            frame_b: QsTransformIr::identity(),
            min_angle: -0.5,
            max_angle: 0.5,
            max_friction_torque: 1.0,
        }),
    }
}

fn mapping(ragdoll_bone: &str, animation_bone: &str) -> BoneMappingIr {
    BoneMappingIr {
        ragdoll_bone: ragdoll_bone.to_string(),
        animation_bone: animation_bone.to_string(),
        ragdoll_from_animation: QsTransformIr::identity(),
    }
}

fn wolf_ir() -> CreatureRagdollIr {
    CreatureRagdollIr {
        name: "SkyrimWolfOwnedRig".to_string(),
        animation_skeleton: RigSkeletonIr {
            name: "WolfAnimationSkeleton".to_string(),
            bones: WOLF_BONES
                .iter()
                .map(|(name, parent)| bone(name, *parent))
                .collect(),
        },
        ragdoll_skeleton: RigSkeletonIr {
            name: "WolfRagdollSkeleton".to_string(),
            bones: vec![
                bone("Canine_COM", None),
                bone("Canine_Pelvis", Some(0)),
                bone("Canine_Head", Some(1)),
            ],
        },
        bodies: vec![
            body("Wolf_COM", "Canine_COM"),
            body("Wolf_Pelvis", "Canine_Pelvis"),
            body("Wolf_Head", "Canine_Head"),
        ],
        constraints: vec![
            hinge("Wolf_COM_Pelvis", "Wolf_COM", "Wolf_Pelvis"),
            hinge("Wolf_Pelvis_Head", "Wolf_Pelvis", "Wolf_Head"),
        ],
        mappings: vec![
            mapping("Canine_COM", "Canine_COM"),
            mapping("Canine_Pelvis", "Canine_Pelvis"),
            mapping("Canine_Head", "Canine_Head"),
        ],
    }
}

fn mechanical_ir() -> CreatureRagdollIr {
    let animation_skeleton = RigSkeletonIr {
        name: "MechanicalAnimationSkeleton".to_string(),
        bones: vec![bone("MachineRoot", None), bone("MachineRotor", Some(0))],
    };
    CreatureRagdollIr {
        name: "MechanicalOwnedRig".to_string(),
        ragdoll_skeleton: animation_skeleton.clone(),
        animation_skeleton,
        bodies: vec![
            body("MachineRootBody", "MachineRoot"),
            body("MachineRotorBody", "MachineRotor"),
        ],
        constraints: vec![hinge(
            "MachineRotorHinge",
            "MachineRootBody",
            "MachineRotorBody",
        )],
        mappings: vec![
            mapping("MachineRoot", "MachineRoot"),
            mapping("MachineRotor", "MachineRotor"),
        ],
    }
}

fn class_count(objects: &[HkxObject], class_name: &str) -> usize {
    objects
        .iter()
        .filter(|object| object.class_name == class_name)
        .count()
}

/// The character ragdoll file in FO4's own layout (deathclaw skeleton.hkx): no Havok 2010 hkp bodies.
#[test]
fn skyrim_wolf_ragdoll_packs_in_the_vanilla_fo4_hknp_layout() {
    let packed = reconstruct_fo4_native_creature_ragdoll_packfile(&wolf_ir()).expect("pack wolf rig");
    let reread = HkxFile::read(&packed).expect("reread wolf rig");
    for (class_name, expected) in [
        ("hkaSkeleton", 2),
        ("hkaSkeletonMapper", 2),
        ("hknpPhysicsSceneData", 1),
        ("hknpRagdollData", 1),
        ("hkpRigidBody", 0),
        ("hkaRagdollInstance", 0),
    ] {
        assert_eq!(class_count(reread.objects(), class_name), expected, "{class_name}");
    }
    let root = &reread.objects()[0];
    let HkxValue::Array(variants) = &root.members[0].value else { panic!("namedVariants") };
    let names = variants
        .iter()
        .map(|variant| match variant.as_object_members().unwrap().iter().find(|m| m.name == "className").map(|m| &m.value) {
            Some(HkxValue::String { value, .. }) => value.clone(),
            other => panic!("{other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(names, ["hkaAnimationContainer", "hknpPhysicsSceneData", "hknpRagdollData", "hkaSkeletonMapper", "hkaSkeletonMapper"]);
}

#[test]
fn skyrim_wolf_ragdoll_embeds_as_fo4_hknp_data_with_bone_targets() {
    let mut ir = wolf_ir();
    for body in &mut ir.bodies {
        body.friction = 0.75;
        body.restitution = 0.400390625;
    }
    let embedded = reconstruct_fo4_embedded_creature_ragdoll(&ir)
        .expect("embed wolf ragdoll for Skeleton.nif");
    let reread = HkxFile::read(&embedded.binary_data).expect("reread embedded wolf ragdoll");

    assert_eq!(reread.objects()[0].class_name, "hknpRagdollData");
    assert_eq!(class_count(reread.objects(), "hkaSkeleton"), 1);
    assert_eq!(embedded.animation_bone_targets.len(), ir.bodies.len());
    assert_eq!(
        embedded.animation_bone_targets,
        ir.bodies
            .iter()
            .map(|body| body.ragdoll_bone.clone())
            .collect::<Vec<_>>()
    );
    let (imported, _) = extract_fo4_hknp_creature_ragdoll(
        &reread,
        &embedded.animation_bone_targets,
        ir.animation_skeleton,
    ).unwrap();
    for body in imported.bodies {
        assert_eq!((body.friction, body.restitution), (0.75, 0.400390625));
    }
}

#[test]
fn character_ragdoll_keeps_the_animation_skeletons_game_units() {
    let mut ir = wolf_ir();
    ir.bodies[0].world_from_body.translation = [0.0, 0.0, 134.86105];
    let packed = reconstruct_fo4_native_creature_ragdoll_packfile(&ir).unwrap();
    let hkx = HkxFile::read(&packed).unwrap();
    let system = hkx.objects().iter().find(|o| o.class_name == "hknpRagdollData").unwrap();
    let HkxValue::Array(bodies) = &system.members.iter().find(|m| m.name == "bodyCinfos").unwrap().value else {
        panic!("missing rigid bodies");
    };
    let fields = bodies[0].as_object_members().unwrap();
    let HkxValue::F32List(position) = &fields.iter().find(|m| m.name == "position").unwrap().value else {
        panic!("missing rigid body position");
    };
    assert!((position[2] - 134.86105).abs() < 0.0001);
}

#[test]
fn embedded_ragdoll_is_in_havok_units_on_the_biped_layer() {
    let mut ir = wolf_ir();
    for body in &mut ir.bodies {
        body.world_from_body.translation = [0.0, 0.0, 69.99125];
        body.collision_filter_info = (1 << 5) | (2 << 10) | (1 << 16);
        let RagdollShapeIr::ConvexHull(hull) = &mut body.shape else {
            unreachable!()
        };
        hull.vertices
            .iter_mut()
            .flatten()
            .for_each(|v| *v *= 69.99125);
    }
    // A source part number (FO3 `Bip01 HeadL` is head, 1) wins over the bone-name guess (0), as corpse XRGD rows need.
    ir.bodies[0].biped_part = Some(fo4_biped_part(&ir.bodies[0].ragdoll_bone) ^ 1);
    let embedded = reconstruct_fo4_embedded_creature_ragdoll(&ir).unwrap();
    let reread = HkxFile::read(&embedded.binary_data).unwrap();
    let Some(HkxValue::Array(bodies)) = reread.objects()[0]
        .members
        .iter()
        .find(|member| member.name == "bodyCinfos")
        .map(|member| &member.value)
    else {
        panic!("no bodyCinfos")
    };
    for (body, source) in bodies.iter().zip(&ir.bodies) {
        let members = body.as_object_members().unwrap();
        let field = |name: &str| &members.iter().find(|m| m.name == name).unwrap().value;
        let expected = 8 | (source.biped_part.unwrap_or_else(|| fo4_biped_part(&source.ragdoll_bone)) << 8);
        assert!(
            matches!(field("collisionFilterInfo"), HkxValue::U32(v) if *v == expected)
                || matches!(field("collisionFilterInfo"), HkxValue::I32(v) if *v as u32 == expected),
            "{} filter {:?}",
            source.ragdoll_bone,
            field("collisionFilterInfo")
        );
        assert!(matches!(
            field("flags"),
            HkxValue::U32(0x10080) | HkxValue::I32(0x10080)
        ));
        let HkxValue::F32List(position) = field("position") else {
            panic!("position is {:?}", field("position"))
        };
        assert!((position[2] - 1.0).abs() < 1e-4, "pelvis z {}", position[2]);
    }
    let Some(HkxValue::Array(motions)) = reread.objects()[0]
        .members
        .iter()
        .find(|member| member.name == "motionCinfos")
        .map(|member| &member.value)
    else {
        panic!("no motionCinfos")
    };
    // A 1 Havok-unit, 1 kg cube: 1/I = 12 / (1² + 1²) = 6; left in game units it would be ~0.001.
    let members = motions[0].as_object_members().unwrap();
    let Some(HkxValue::F32List(inverse_inertia)) = members
        .iter()
        .find(|m| m.name == "inverseInertiaLocal")
        .map(|m| &m.value)
    else {
        panic!("no inverseInertiaLocal")
    };
    assert!(
        (inverse_inertia[0] - 6.0).abs() < 0.5,
        "1/I {inverse_inertia:?}"
    );
}

#[test]
fn fo4_ragdoll_and_fixed_constraints_pack_with_target_signatures() {
    let mut ir = mechanical_ir();
    ir.constraints[0].kind = ConstraintKindIr::Fixed {
        frame_a: QsTransformIr::identity(),
        frame_b: QsTransformIr::identity(),
    };
    ir.constraints.push(ConstraintIr {
        name: "MachineRotorRagdoll".to_string(),
        body_a: "MachineRootBody".to_string(),
        body_b: "MachineRotorBody".to_string(),
        kind: ConstraintKindIr::Ragdoll(RagdollLimitsIr {
            frame_a: QsTransformIr::identity(),
            frame_b: QsTransformIr::identity(),
            cone_limit: 0.6,
            plane_min: -0.4,
            plane_max: 0.7,
            twist_min: -0.2,
            twist_max: 0.2,
            max_friction_torque: 3.0,
        }),
    });
    let packed = reconstruct_fo4_creature_ragdoll_packfile(&ir).expect("pack constraints");
    let reread = HkxFile::read(&packed).expect("reread constraints");
    let fixed = reread
        .objects()
        .iter()
        .find(|object| object.class_name == "hkpFixedConstraintData")
        .expect("fixed constraint data");
    let ragdoll = reread
        .objects()
        .iter()
        .find(|object| object.class_name == "hkpRagdollConstraintData")
        .expect("ragdoll constraint data");
    assert_eq!(fixed.signature, 0x302a_dc45);
    assert_eq!(ragdoll.signature, 0xb77d_2036);
    assert_eq!(class_count(reread.objects(), "hkpConstraintInstance"), 4);

    let motors = ragdoll
        .members
        .iter()
        .find(|member| member.name == "atoms")
        .and_then(|member| member.value.as_object_members())
        .and_then(|atoms| atoms.iter().find(|member| member.name == "ragdollMotors"))
        .and_then(|member| member.value.as_object_members())
        .and_then(|fields| fields.iter().find(|member| member.name == "motors"))
        .expect("ragdoll motor slots");
    assert_eq!(
        motors.value,
        HkxValue::Array(vec![
            HkxValue::Pointer(None),
            HkxValue::Pointer(None),
            HkxValue::Pointer(None),
        ])
    );
}

#[test]
fn invalid_ragdoll_ir_is_rejected_before_packing() {
    let mut capsule = mechanical_ir();
    capsule.bodies[0].shape = RagdollShapeIr::Capsule {
        vertex_a: [0.0, 0.0, -0.5],
        vertex_b: [0.0, 0.0, 0.5],
        radius: 0.25,
    };
    assert!(matches!(
        reconstruct_fo4_creature_ragdoll_packfile(&capsule),
        Err(CreatureRagdollError::UnsupportedTargetShape { shape, .. }) if shape == "capsule"
    ));

    let mut unmapped = mechanical_ir();
    unmapped.mappings.pop();
    assert_eq!(
        reconstruct_fo4_creature_ragdoll_packfile(&unmapped),
        Err(CreatureRagdollError::BodyMappingMissing {
            body: "MachineRotorBody".to_string(),
        })
    );

    let mut dangling = mechanical_ir();
    dangling.constraints[0].body_b = "MissingBody".to_string();
    assert_eq!(
        reconstruct_fo4_creature_ragdoll_packfile(&dangling),
        Err(CreatureRagdollError::ConstraintBodyMissing {
            constraint: "MachineRotorHinge".to_string(),
            body: "MissingBody".to_string(),
        })
    );

    let mut non_finite = mechanical_ir();
    non_finite.bodies[0].mass_properties.inertia_diagonal[1] = f32::NAN;
    assert!(matches!(
        reconstruct_fo4_creature_ragdoll_packfile(&non_finite),
        Err(CreatureRagdollError::NonFinite { path }) if path.ends_with("inertia[1]")
    ));
}

#[test]
fn malleable_constraints_pack_as_their_inner_constraint() {
    let cases = [
        (
            ConstraintKindIr::Hinge(HingeIr {
                frame_a: QsTransformIr::identity(),
                frame_b: QsTransformIr::identity(),
            }),
            "hkpHingeConstraintData",
        ),
        (
            mechanical_ir().constraints[0].kind.clone(),
            "hkpLimitedHingeConstraintData",
        ),
        (
            ConstraintKindIr::Prismatic(PrismaticIr {
                frame_a: QsTransformIr::identity(),
                frame_b: QsTransformIr::identity(),
                min_distance: -0.7,
                max_distance: 1.3,
                max_friction_force: 2.0,
            }),
            "hkpPrismaticConstraintData",
        ),
        (
            ConstraintKindIr::Ragdoll(RagdollLimitsIr {
                frame_a: QsTransformIr::identity(),
                frame_b: QsTransformIr::identity(),
                cone_limit: 0.6,
                plane_min: -0.4,
                plane_max: 0.7,
                twist_min: -0.2,
                twist_max: 0.2,
                max_friction_torque: 3.0,
            }),
            "hkpRagdollConstraintData",
        ),
    ];
    for (inner, class_name) in cases {
        let mut ir = mechanical_ir();
        ir.constraints[0].kind = inner.clone();
        // The embedded copy is in Havok units, so its prismatic limits differ from the packfile's.
        let plain = [
            reconstruct_fo4_creature_ragdoll_packfile(&ir).unwrap(),
            reconstruct_fo4_embedded_creature_ragdoll(&ir)
                .unwrap()
                .binary_data,
        ]
        .map(|bytes| HkxFile::read(&bytes).unwrap());
        ir.constraints[0].kind = ConstraintKindIr::Malleable {
            inner: Box::new(inner),
            strength: 0.9,
        };
        let packed = reconstruct_fo4_creature_ragdoll_packfile(&ir).unwrap();
        let embedded = reconstruct_fo4_embedded_creature_ragdoll(&ir).unwrap();
        for (bytes, plain) in [packed, embedded.binary_data].into_iter().zip(&plain) {
            let reread = HkxFile::read(&bytes).unwrap();
            assert!(
                reread
                    .objects()
                    .iter()
                    .all(|object| object.class_name != "hknpMalleableConstraintData")
            );
            let constraint = |file: &'_ HkxFile| {
                file.objects()
                    .iter()
                    .find(|object| object.class_name == class_name)
                    .unwrap()
                    .members
                    .clone()
            };
            assert_eq!(constraint(&reread), constraint(plain));
        }
    }
}

#[test]
fn malleable_constraint_rejects_invalid_strength_and_inner_limits() {
    for strength in [f32::NAN, f32::INFINITY, -0.01] {
        let mut ir = mechanical_ir();
        ir.constraints[0].kind = ConstraintKindIr::Malleable {
            inner: Box::new(ir.constraints[0].kind.clone()),
            strength,
        };
        assert!(reconstruct_fo4_creature_ragdoll_packfile(&ir).is_err());
    }
    let mut ir = mechanical_ir();
    let ConstraintKindIr::LimitedHinge(mut hinge) = ir.constraints[0].kind.clone() else {
        unreachable!()
    };
    hinge.min_angle = 2.0;
    ir.constraints[0].kind = ConstraintKindIr::Malleable {
        inner: Box::new(ConstraintKindIr::LimitedHinge(hinge)),
        strength: 0.9,
    };
    assert!(matches!(
        reconstruct_fo4_creature_ragdoll_packfile(&ir),
        Err(CreatureRagdollError::InvalidAngleRange { .. })
    ));
}
