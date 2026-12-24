use std::collections::HashSet;

use havok_native::cloth::bake::bake_cloth_setup;
use havok_native::cloth::reverse::{reverse_cloth_data, reverse_cloth_data_lossy};
use havok_native::cloth::runtime::ClothData;
use havok_native::cloth::setup::buffer_setup::BufferType;
use havok_native::cloth::setup::constraint_setup::{
    BendStiffnessSetup, ConstraintSetupObject, OpaqueConstraintSetup, StandardLinkSetup,
    VolumeSetup,
};
use havok_native::cloth::setup::mesh::{SetupMesh, SimulationSetupMesh};
use havok_native::cloth::setup::operator_setup::{
    OpaqueOperatorSetup, OperatorSetupObject, SkinSetup,
};
use havok_native::cloth::setup::types::{VertexFloatInput, VertexSelectionInput};
use havok_native::cloth::setup::{
    BufferSetupObject, ClothSetupObject, SimClothSetupObject, TransformSetSetupObject,
};
use havok_native::cloth::validate::validate_cloth_data;
use havok_native::hkx::model::HkxObject;
use havok_native::hkx::types::HkxValue;
use havok_native::hkx::{HkxFile, HkxMember};

const FIXTURE_PATH: &str = "tests/fixtures/cloth_setup_min.json";

fn line_mesh(n: usize, triangles: Vec<[u32; 3]>) -> SimulationSetupMesh {
    SimulationSetupMesh {
        positions: (0..n).map(|i| [i as f32, 0.0, 0.0, 0.0]).collect(),
        triangles,
        ..Default::default()
    }
}

/// 2×2 grid: 0-1 top, 2-3 bottom; triangles (0,1,2),(1,3,2) → 5 unique edges.
fn grid_mesh() -> SimulationSetupMesh {
    SimulationSetupMesh {
        positions: vec![
            [0.0, 1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0],
        ],
        triangles: vec![[0, 1, 2], [1, 3, 2]],
        ..Default::default()
    }
}

fn standard_links() -> ConstraintSetupObject {
    ConstraintSetupObject::StandardLink(StandardLinkSetup {
        name: "Links".to_string(),
        stiffness: VertexFloatInput::constant(1.0),
        ..Default::default()
    })
}

fn single_cloth(sim_cloth: SimClothSetupObject) -> ClothSetupObject {
    ClothSetupObject {
        name: "Setup".to_string(),
        sim_cloth_setups: vec![sim_cloth],
        ..Default::default()
    }
}

fn grid_setup(extra_constraints: Vec<ConstraintSetupObject>) -> ClothSetupObject {
    let mut constraint_setups = vec![standard_links()];
    constraint_setups.extend(extra_constraints);
    single_cloth(SimClothSetupObject {
        name: "Grid".to_string(),
        simulation_mesh: Some(grid_mesh()),
        constraint_setups,
        fixed_particles: VertexSelectionInput::none(),
        ..Default::default()
    })
}

fn find<'a>(hkx: &'a HkxFile, class_name: &str) -> &'a HkxObject {
    hkx.objects()
        .iter()
        .find(|o| o.class_name == class_name)
        .unwrap_or_else(|| panic!("{class_name} not emitted"))
}

fn member<'a>(members: &'a [HkxMember], name: &str) -> &'a HkxValue {
    &members
        .iter()
        .find(|m| m.name == name)
        .unwrap_or_else(|| panic!("member '{name}' not found"))
        .value
}

fn array<'a>(value: &'a HkxValue) -> &'a [HkxValue] {
    match value {
        HkxValue::Array(items) => items,
        other => panic!("expected Array, got {other:?}"),
    }
}

fn fields(value: &HkxValue) -> &[HkxMember] {
    match value {
        HkxValue::Object(members) => members,
        other => panic!("expected Object, got {other:?}"),
    }
}

fn names(members: &[HkxMember]) -> HashSet<&str> {
    members.iter().map(|m| m.name.as_str()).collect()
}

fn as_u32(value: &HkxValue) -> u32 {
    match value {
        HkxValue::U32(v) => *v,
        HkxValue::U16(v) => *v as u32,
        HkxValue::I32(v) => *v as u32,
        other => panic!("expected integer, got {other:?}"),
    }
}

#[test]
fn min_fixture_json_round_trips_bakes_and_reverses() {
    let src = std::fs::read_to_string(FIXTURE_PATH).expect("cloth_setup_min.json fixture missing");
    let setup = ClothSetupObject::from_json(&src).expect("from_json failed");
    let v_src: serde_json::Value = serde_json::from_str(&src).unwrap();
    let v_out: serde_json::Value = serde_json::from_str(&setup.to_json().unwrap()).unwrap();
    assert_eq!(v_src, v_out, "JSON round-trip mismatch");

    let hkx = bake_cloth_setup(&setup).expect("bake failed");
    assert!(hkx.objects().iter().any(|o| o.class_name == "hkRootLevelContainer"));
    let cloth_data_count = hkx
        .objects()
        .iter()
        .filter(|o| o.class_name == "hclClothData")
        .count();
    assert_eq!(cloth_data_count, 1);

    let cloth = ClothData::from_hkx_file(&hkx).expect("baked HKX has hclClothData");
    let reversed = reverse_cloth_data(&cloth).expect("strict reverse on min fixture");
    assert_eq!(reversed.buffer_setups.len(), setup.buffer_setups.len());
    assert_eq!(reversed.transform_set_setups.len(), setup.transform_set_setups.len());
    assert_eq!(reversed.sim_cloth_setups.len(), setup.sim_cloth_setups.len());
    assert!(reversed.operator_setups.len() >= setup.operator_setups.len());
}

#[test]
fn bake_rejects_invalid_setups() {
    assert!(bake_cloth_setup(&ClothSetupObject::default()).is_err());

    // 65,536 = u16::MAX + 1 particles.
    let too_many = single_cloth(SimClothSetupObject {
        simulation_mesh: Some(line_mesh(65536, vec![[0, 1, 2], [1, 3, 2]])),
        constraint_setups: vec![standard_links()],
        particle_mass: VertexFloatInput::constant(0.1),
        ..Default::default()
    });
    let msg = bake_cloth_setup(&too_many).unwrap_err().to_string();
    assert!(msg.contains("65536") || msg.contains("particle"), "{msg}");
}

/// Member shapes that silently break the runtime parse when wrong.
#[test]
fn baked_grid_matches_sdk_member_shapes() {
    let setup = grid_setup(vec![
        ConstraintSetupObject::BendStiffness(BendStiffnessSetup {
            name: "Bend".to_string(),
            bend_stiffness: VertexFloatInput::constant(0.5),
            ..Default::default()
        }),
        ConstraintSetupObject::Volume(VolumeSetup {
            name: "Vol".to_string(),
            ..Default::default()
        }),
    ]);
    let hkx = bake_cloth_setup(&setup).expect("bake failed");

    // HCL_PLATFORM_X64 = 2; 0 (invalid) may disable cloth.
    assert_eq!(
        member(&find(&hkx, "hclClothData").members, "targetPlatform"),
        &HkxValue::U32(2)
    );

    let scd = find(&hkx, "hclSimClothData");
    // simulationInfo (hk_2014.1.0) holds the tolerance and the pinch / landscape / transfer switches.
    let sim_info = names(fields(member(&scd.members, "simulationInfo")));
    assert_eq!(
        sim_info,
        HashSet::from([
            "gravity",
            "globalDampingPerSecond",
            "collisionTolerance",
            "subSteps",
            "pinchDetectionEnabled",
            "landscapeCollisionEnabled",
            "transferMotionEnabled",
        ])
    );
    let scd_names = names(&scd.members);
    assert!(!scd_names.contains("pinchDetectionEnabled"));
    assert!(!scd_names.contains("numConstraints"));

    // The class has no `Set` suffix and no stiffness field.
    assert!(!hkx.objects().iter().any(|o| o.class_name == "hclVolumeConstraintSet"));
    let volume = names(&find(&hkx, "hclVolumeConstraint").members);
    assert!(volume.contains("frameDatas") && volume.contains("applyDatas"));
    assert!(!volume.contains("stiffness"));

    let bend_links = array(member(&find(&hkx, "hclBendStiffnessConstraintSet").members, "links"));
    assert!(!bend_links.is_empty());
    assert_eq!(
        names(fields(&bend_links[0])),
        HashSet::from([
            "particleA",
            "particleB",
            "particleC",
            "particleD",
            "weightA",
            "weightB",
            "weightC",
            "weightD",
            "restCurvature",
            "bendStiffness",
        ])
    );
}

#[test]
fn standard_links_cover_each_edge_in_disjoint_batches() {
    let hkx = bake_cloth_setup(&grid_setup(vec![])).expect("bake failed");
    let cset = find(&hkx, "hclStandardLinkConstraintSet");
    let links: Vec<(u32, u32)> = array(member(&cset.members, "links"))
        .iter()
        .map(|l| {
            let f = fields(l);
            (as_u32(member(f, "particleA")), as_u32(member(f, "particleB")))
        })
        .collect();
    assert_eq!(links.len(), 5, "one link per unique grid edge");

    for (bi, batch) in array(member(&cset.members, "batches")).iter().enumerate() {
        let f = fields(batch);
        let start = as_u32(member(f, "startLink"));
        let num = as_u32(member(f, "numLinks"));
        let mut seen = HashSet::new();
        for li in start..start + num {
            let (a, b) = links[li as usize];
            assert!(seen.insert(a) && seen.insert(b), "batch {bi} reuses a particle");
        }
    }
}

#[test]
fn object_space_skin_packs_vanilla_blocks_that_reproduce_the_mesh() {
    use havok_native::cloth::rig;
    // Bone k sits at x = k with a quarter turn about z, so boneFromSkinMesh is not a pure translation.
    let bind = |k: usize| -> rig::Mat4 {
        [[0.0, -1.0, 0.0, k as f64], [1.0, 0.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]]
    };
    let weights = |n: usize| -> Vec<[f32; 2]> { (0..n).map(|b| [b as f32, (n - b) as f32]).collect() };
    // 1, 2, 3 influences, and 6 (kept to the 4 heaviest); bone 7 is never used.
    let bone_weights = vec![weights(1), weights(2), weights(3), weights(6), weights(2)];
    let positions = vec![
        [0.0, 0.0, 0.0, 0.0],
        [10.0, 0.0, 0.0, 0.0],
        [0.0, 10.0, 0.0, 0.0],
        [10.0, 10.0, 0.0, 0.0],
        [5.0, 5.0, 40.0, 0.0],
    ];
    let triangles = vec![[0, 1, 2], [1, 3, 2], [0, 2, 4]];
    let bone_names: Vec<String> = (0..8).map(|i| format!("Bone_{i}")).collect();
    let source_mesh = Box::new(SetupMesh {
        bone_names: bone_names.clone(),
        bone_weights,
        positions: positions.clone(),
        triangles: triangles.clone(),
        ..Default::default()
    });
    let setup = ClothSetupObject {
        name: "SkinSetup".to_string(),
        sim_cloth_setups: vec![SimClothSetupObject {
            name: "SkinCloth".to_string(),
            simulation_mesh: Some(SimulationSetupMesh {
                positions: positions.clone(),
                triangles,
                source_mesh: Some(source_mesh),
                ..Default::default()
            }),
            ..Default::default()
        }],
        transform_set_setups: vec![TransformSetSetupObject {
            name: "BoneTS".to_string(),
            bone_names,
            parent_indices: vec![-1; 8],
            bind_world: (0..8).map(|k| rig::to_havok(&bind(k)).try_into().unwrap()).collect(),
            ..Default::default()
        }],
        buffer_setups: vec![BufferSetupObject {
            name: "OutBuf".to_string(),
            buffer_type: BufferType::SimCloth as u8,
            ..Default::default()
        }],
        operator_setups: vec![OperatorSetupObject::Skin(SkinSetup {
            name: "SkinOp".to_string(),
            transform_set_name: "BoneTS".to_string(),
            output_buffer_name: "OutBuf".to_string(),
            ..Default::default()
        })],
        ..Default::default()
    };

    let hkx = bake_cloth_setup(&setup).expect("bake must succeed with skin weights");
    let skin = &find(&hkx, "hclObjectSpaceSkinPNOperator").members;
    let subset: Vec<usize> = array(member(skin, "transformSubset")).iter().map(|v| as_u32(v) as usize).collect();
    assert_eq!(subset, (0..4).collect::<Vec<_>>(), "only the 4 heaviest influences are kept");
    let matrix = |v: &HkxValue| match v {
        HkxValue::F32List(l) => rig::from_havok(&l.as_slice().try_into().unwrap()),
        other => panic!("expected matrix, got {other:?}"),
    };
    let binds: Vec<rig::Mat4> = array(member(skin, "boneFromSkinMeshTransforms")).iter().map(matrix).collect();
    for (k, b) in binds.iter().enumerate() {
        let id = rig::mul(&bind(subset[k]), b);
        assert!((0..4).all(|r| (0..4).all(|c| (id[r][c] - rig::IDENTITY[r][c]).abs() < 1e-6)), "bone {k}");
    }

    let deformer = fields(member(skin, "objectSpaceDeformer"));
    let blocks = ["fourBlendEntries", "threeBlendEntries", "twoBlendEntries", "oneBlendEntries"]
        .map(|k| array(member(deformer, k)).to_vec());
    assert_eq!(blocks.iter().map(Vec::len).collect::<Vec<_>>(), vec![1, 1, 1, 1]);
    let controls: Vec<u32> = array(member(deformer, "controlBytes")).iter().map(|v| match v {
        HkxValue::U8(b) => *b as u32,
        other => panic!("{other:?}"),
    }).collect();
    assert_eq!(controls, vec![0, 1, 2, 3]);
    let local_pns = array(member(skin, "localPNs"));
    let unpack = |v: &[HkxValue]| -> [f64; 3] {
        let c: Vec<i16> = v.iter().map(|x| match x { HkxValue::I16(i) => *i, o => panic!("{o:?}") }).collect();
        let step = f64::from(f32::from_bits(u32::from(c[3] as u16) << 16)) * 65536.0;
        [c[0], c[1], c[2]].map(|x| f64::from(x) * step)
    };
    let mut skinned = vec![None; positions.len()];
    for (kind, block) in blocks.iter().enumerate() {
        let entry = fields(&block[0]);
        let count = 4 - kind;
        let verts: Vec<usize> = array(member(entry, "vertexIndices")).iter().map(|v| as_u32(v) as usize).collect();
        let bones: Vec<usize> = array(member(entry, "boneIndices")).iter().map(|v| as_u32(v) as usize).collect();
        let weights: Vec<u32> = if count == 1 {
            vec![255; 16]
        } else {
            array(member(entry, "boneWeights")).iter().map(|v| match v { HkxValue::U8(w) => *w as u32, o => panic!("{o:?}") }).collect()
        };
        let packed = array(member(fields(&local_pns[kind]), "localPosition"));
        for lane in 0..16 {
            let local = unpack(&packed[lane * 4..lane * 4 + 4]);
            let lane_weights = &weights[lane * count..(lane + 1) * count];
            assert_eq!(lane_weights.iter().sum::<u32>(), 255);
            let mut p = [0.0; 3];
            for slot in 0..count {
                let b = bones[lane * count + slot];
                let q = rig::transform_point(&rig::mul(&bind(subset[b]), &binds[b]), local);
                (0..3).for_each(|i| p[i] += q[i] * f64::from(lane_weights[slot]) / 255.0);
            }
            skinned[verts[lane]] = Some(p);
        }
    }
    for (v, p) in skinned.iter().enumerate() {
        let p = p.unwrap_or_else(|| panic!("vertex {v} is in no block"));
        assert!((0..3).all(|i| (p[i] - f64::from(positions[v][i])).abs() < 0.01), "vertex {v}: {p:?}");
    }
}

#[test]
fn particle_mass_channel_rescale_and_zero_mass_autofix() {
    let mut channel_mesh = line_mesh(3, vec![[0, 1, 2]]);
    channel_mesh
        .vertex_float_channels
        .insert("mass".to_string(), vec![0.1, 0.2, 0.3]);
    let hkx = bake_cloth_setup(&single_cloth(SimClothSetupObject {
        simulation_mesh: Some(channel_mesh),
        particle_mass: VertexFloatInput::channel("mass"),
        fixed_particles: VertexSelectionInput::none(),
        ..Default::default()
    }))
    .expect("bake with mass channel");
    let masses: Vec<f32> = array(member(&find(&hkx, "hclSimClothData").members, "particleDatas"))
        .iter()
        .map(|p| match member(fields(p), "mass") {
            HkxValue::F32(f) => *f,
            other => panic!("mass not F32: {other:?}"),
        })
        .collect();
    assert_eq!(masses.len(), 3);
    for (got, want) in masses.iter().zip([0.1, 0.2, 0.3]) {
        assert!((got - want).abs() < 1e-5, "mass {got} != {want}");
    }

    let hkx = bake_cloth_setup(&single_cloth(SimClothSetupObject {
        simulation_mesh: Some(line_mesh(3, vec![[0, 1, 2]])),
        particle_mass: VertexFloatInput::constant(0.1),
        rescale_mass: true,
        total_mass: 1.5,
        fixed_particles: VertexSelectionInput::none(),
        ..Default::default()
    }))
    .expect("bake with rescale_mass");
    match member(&find(&hkx, "hclSimClothData").members, "totalMass") {
        HkxValue::F32(tm) => assert!((tm - 1.5).abs() < 1e-4, "totalMass {tm}"),
        other => panic!("totalMass not F32: {other:?}"),
    }

    let hkx = bake_cloth_setup(&single_cloth(SimClothSetupObject {
        simulation_mesh: Some(line_mesh(4, vec![[0, 1, 2], [1, 3, 2]])),
        constraint_setups: vec![standard_links()],
        particle_mass: VertexFloatInput::constant(0.0),
        ..Default::default()
    }))
    .expect("bake with zero-mass particles");
    let result = validate_cloth_data(ClothData::from_hkx_file(&hkx).as_ref());
    assert!(
        !result.warnings().iter().any(|i| i.code == "ZERO_MASS_MOVABLE"),
        "zero-mass movable particles must be auto-pinned"
    );
}

#[test]
fn opaque_classes_survive_bake_and_reverse() {
    let setup = ClothSetupObject {
        name: "OpaqueSetup".to_string(),
        sim_cloth_setups: vec![SimClothSetupObject {
            name: "OpaqueCloth".to_string(),
            simulation_mesh: Some(line_mesh(3, vec![[0, 1, 2]])),
            constraint_setups: vec![ConstraintSetupObject::Opaque(OpaqueConstraintSetup {
                name: "MyOpaqueCSet".to_string(),
                class_name: "hclSentinelFakeConstraintSet".to_string(),
                members: vec![HkxMember {
                    name: "sentinelConstraintField".to_string(),
                    value: HkxValue::U32(99),
                }],
            })],
            ..Default::default()
        }],
        operator_setups: vec![OperatorSetupObject::Opaque(OpaqueOperatorSetup {
            name: "MyOpaqueOp".to_string(),
            class_name: "hclSentinelFakeOperator".to_string(),
            members: vec![HkxMember {
                name: "sentinelField".to_string(),
                value: HkxValue::U32(42),
            }],
        })],
        ..Default::default()
    };
    let hkx = bake_cloth_setup(&setup).expect("bake with opaque classes");
    find(&hkx, "hclSentinelFakeOperator");
    find(&hkx, "hclSentinelFakeConstraintSet");

    let cloth = ClothData::from_hkx_file(&hkx).expect("baked HKX must parse as ClothData");
    let reversed = reverse_cloth_data_lossy(&cloth);
    assert!(reversed.operator_setups.iter().any(|op| {
        matches!(op, OperatorSetupObject::Opaque(s) if s.class_name == "hclSentinelFakeOperator")
    }));
    let rebaked = bake_cloth_setup(&reversed).expect("re-bake after reverse");
    find(&rebaked, "hclSentinelFakeOperator");
}

/// Integer-normalised JSON of a value, so layouts compare across reader and baker integer types.
fn layout_json(value: &HkxValue) -> serde_json::Value {
    match value {
        HkxValue::Object(m) | HkxValue::TypedObject { members: m, .. } => serde_json::Value::Object(
            m.iter().map(|x| (x.name.clone(), layout_json(&x.value))).collect(),
        ),
        HkxValue::Array(items) => items.iter().map(layout_json).collect(),
        HkxValue::U8(v) => serde_json::json!(v),
        HkxValue::I8(v) => serde_json::json!(v),
        other => serde_json::json!(as_u32(other)),
    }
}

fn layouts_by_class(hkx: &HkxFile) -> Vec<(String, serde_json::Value)> {
    hkx.objects()
        .iter()
        .filter(|o| o.class_name.ends_with("BufferDefinition"))
        .map(|o| (o.class_name.clone(), layout_json(member(&o.members, "bufferLayout"))))
        .collect()
}

/// Region generate -> bake must lint clean and carry the buffer layouts vanilla FO4 uses for the same buffer classes
/// (FO4's bathrobe cloth, read from FO4_EXTRACTED_DIR when set).
#[test]
fn region_bake_validates_with_vanilla_buffer_layouts() {
    use havok_native::api;
    let positions: Vec<[f32; 4]> =
        (0..16).map(|i| [(i % 4) as f32 * 5.0, 0.0, -((i / 4) as f32) * 5.0, 0.0]).collect();
    let mut triangles = Vec::new();
    for r in 0..3 {
        for c in 0..3 {
            let v = r * 4 + c;
            triangles.push([v, v + 1, v + 4]);
            triangles.push([v + 1, v + 5, v + 4]);
        }
    }
    let region = serde_json::json!({
        "name": "ClothRegion", "positions": positions, "triangles": triangles, "fixed_indices": [0, 1, 2, 3],
    });
    let setup = api::cloth_region_generate(&region.to_string(), "thin_cloth", "{}").unwrap();
    let blob = api::cloth_bake(&setup).unwrap();
    let report: serde_json::Value = serde_json::from_str(&api::cloth_validate(&blob).unwrap()).unwrap();
    assert_eq!(report["valid"], true, "cloth_validate: {report}");

    let Some(nif) = havok_native::test_support::game_file("FO4_EXTRACTED_DIR", "meshes/clothes/bathrobe/outfitm.nif") else {
        return;
    };
    let vanilla_blob = havok_native::test_support::embedded_packfile(&nif, 0).expect("the bathrobe carries its cloth");
    let vanilla = layouts_by_class(&havok_native::hkx::read_packfile(&vanilla_blob).unwrap());
    let vanilla_of = |class: &str| {
        vanilla.iter().find(|(c, _)| c == class).map(|(_, l)| l.clone()).expect(class)
    };

    let baked = layouts_by_class(&havok_native::hkx::read_packfile(&blob).unwrap());
    assert!(!baked.is_empty());
    for (class, layout) in &baked {
        assert_eq!(layout, &vanilla_of(class), "{class} layout differs from the vanilla cape");
    }

    let mut scratch_setup = grid_setup(vec![]);
    scratch_setup.buffer_setups = vec![BufferSetupObject {
        name: "scratch".to_string(),
        buffer_type: BufferType::Scratch as u8,
        ..Default::default()
    }];
    let hkx = bake_cloth_setup(&scratch_setup).unwrap();
    let scratch = layouts_by_class(&hkx);
    assert_eq!(scratch[0].0, "hclScratchBufferDefinition");
    assert_eq!(scratch[0].1, vanilla_of("hclScratchBufferDefinition"));
}

/// Region generate with the source mesh's skin: the transform set and `hkaSkeleton` are the skin bones (parents first),
/// particles skin to the body bone above the cloth bone, and capsules bind to real leg/spine bones.
#[test]
fn region_bake_with_skin_builds_the_vanilla_rig() {
    use havok_native::{api, cloth::rig};
    let translation = |x: f32, y: f32, z: f32| {
        let mut m = rig::IDENTITY;
        m[0][3] = x.into();
        m[1][3] = y.into();
        m[2][3] = z.into();
        rig::to_havok(&m)
    };
    // Child listed before its parents on purpose.
    let bones = serde_json::json!([
        {"name": "Cloth_BN_Cape_01", "parent": 1, "world": translation(0.0, -5.0, 95.0)},
        {"name": "Spine2", "parent": 2, "world": translation(0.0, 0.0, 100.0)},
        {"name": "Pelvis", "parent": -1, "world": translation(0.0, 0.0, 70.0)},
        {"name": "LLeg_Thigh", "parent": 2, "world": translation(-6.0, 0.0, 68.0)},
        {"name": "LLeg_Calf", "parent": 3, "world": translation(-7.0, 0.0, 40.0)},
    ]);
    let positions: Vec<[f32; 4]> =
        (0..16).map(|i| [(i % 4) as f32 * 5.0 - 7.5, -5.0, 100.0 - (i / 4) as f32 * 5.0, 0.0]).collect();
    let mut triangles = Vec::new();
    for r in 0..3 {
        for c in 0..3 {
            let v = r * 4 + c;
            triangles.push([v, v + 1, v + 4]);
            triangles.push([v + 1, v + 5, v + 4]);
        }
    }
    let weights: Vec<serde_json::Value> = (0..16)
        .map(|i| if i < 4 { serde_json::json!([[1, 1.0]]) } else { serde_json::json!([[0, 0.7], [1, 0.3]]) })
        .collect();
    let region = serde_json::json!({
        "name": "Cape", "positions": positions, "triangles": triangles, "fixed_indices": [0, 1, 2, 3],
        "skin": {"bones": bones, "weights": weights},
    });
    let setup = api::cloth_region_generate(&region.to_string(), "thin_cloth", "{}").unwrap();
    let blob = api::cloth_bake(&setup).unwrap();
    let report: serde_json::Value = serde_json::from_str(&api::cloth_validate(&blob).unwrap()).unwrap();
    assert_eq!(report["valid"], true, "cloth_validate: {report}");
    let hkx = havok_native::hkx::read_packfile(&blob).unwrap();

    let skeleton = &find(&hkx, "hkaSkeleton").members;
    let bone_names: Vec<String> = array(member(skeleton, "bones"))
        .iter()
        .map(|b| match member(fields(b), "name") {
            HkxValue::String { value, .. } => value.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(bone_names, ["Pelvis", "Spine2", "Cloth_BN_Cape_01", "LLeg_Thigh", "LLeg_Calf"]);
    let parents: Vec<i16> = array(member(skeleton, "parentIndices"))
        .iter()
        .map(|v| if let HkxValue::I16(p) = v { *p } else { panic!("{v:?}") })
        .collect();
    assert_eq!(parents, [-1, 0, 1, 0, 3]);
    let HkxValue::F32List(cloth_pose) = &array(member(skeleton, "referencePose"))[2] else { panic!() };
    assert_eq!(&cloth_pose[..3], &[0.0, -5.0, -5.0], "parent-relative reference pose");
    assert_eq!(as_u32(member(&find(&hkx, "hclTransformSetDefinition").members, "numTransforms")), 5);

    let skin = &find(&hkx, "hclObjectSpaceSkinPNOperator").members;
    let subset: Vec<u32> = array(member(skin, "transformSubset")).iter().map(as_u32).collect();
    assert_eq!(subset, [1], "particles follow Spine2, the undriven parent of the cloth bone");

    let deform = &find(&hkx, "hclSimpleMeshBoneDeformOperator").members;
    let pairs = array(member(deform, "triangleBonePairs"));
    assert_eq!(pairs.len(), 1);
    assert_eq!(as_u32(member(fields(&pairs[0]), "boneOffset")), 2 * 64);
    let tri = as_u32(member(fields(&pairs[0]), "triangleOffset")) as usize / 6;
    let [a, b, c] = triangles[tri].map(|v| positions[v].map(f64::from));
    let frame = rig::triangle_frame([a[0], a[1], a[2]], [b[0], b[1], b[2]], [c[0], c[1], c[2]]);
    let HkxValue::F32List(local) = &array(member(deform, "localBoneTransforms"))[0] else { panic!() };
    let bone = rig::mul(&frame, &rig::from_havok(&local.as_slice().try_into().unwrap()));
    assert!(((bone[0][3] - 0.0).abs() + (bone[1][3] + 5.0).abs() + (bone[2][3] - 95.0).abs()) < 1e-3, "{bone:?}");

    let sim = &find(&hkx, "hclSimClothData").members;
    assert_eq!(array(member(sim, "fixedParticles")).len(), 4);
    assert_eq!(array(member(&find(&hkx, "hclMoveParticlesOperator").members, "vertexParticlePairs")).len(), 4);
    let map = fields(member(sim, "collidableTransformMap"));
    let indices: Vec<u32> = array(member(map, "transformIndices")).iter().map(as_u32).collect();
    assert_eq!(indices, [3, 0], "thigh and spine capsules on LLeg_Thigh and Pelvis");
    let states: Vec<Vec<u32>> = hkx
        .objects()
        .iter()
        .filter(|o| o.class_name == "hclClothState")
        .map(|o| array(member(&o.members, "operators")).iter().map(as_u32).collect())
        .collect();
    assert_eq!(states, [vec![0, 1, 2, 3], vec![0, 4, 3]]);

    let (with_capsule, idx) =
        api::cloth_add_capsule(&blob, "LLeg_Calf", 4.0, [0.0; 4], [0.0, 10.0, 0.0, 0.0], 0).unwrap();
    assert_eq!(idx, 2);
    let report: serde_json::Value = serde_json::from_str(&api::cloth_validate(&with_capsule).unwrap()).unwrap();
    assert_eq!(report["valid"], true, "cloth_validate after Add Capsule: {report}");
    let hkx = havok_native::hkx::read_packfile(&with_capsule).unwrap();
    let sim = &find(&hkx, "hclSimClothData").members;
    let map = fields(member(sim, "collidableTransformMap"));
    assert_eq!(array(member(map, "transformIndices")).iter().map(as_u32).collect::<Vec<_>>(), [3, 0, 4]);
    assert_eq!(array(member(map, "offsets")).len(), 3);
    assert_eq!(array(member(sim, "collidablePinchingDatas")).len(), 3);
    // Fixed particles keep an empty mask, as vanilla's do.
    assert!(array(member(sim, "staticCollisionMasks")).iter().all(|m| matches!(as_u32(m), 0 | 0b111)));
    let without = api::cloth_remove_capsule(&with_capsule, 0, 0).unwrap();
    let hkx = havok_native::hkx::read_packfile(&without).unwrap();
    let sim = &find(&hkx, "hclSimClothData").members;
    assert!(array(member(sim, "staticCollisionMasks")).iter().all(|m| matches!(as_u32(m), 0 | 0b11)));
    assert_eq!(array(member(fields(member(sim, "collidableTransformMap")), "offsets")).len(), 2);
    assert!(api::cloth_add_capsule(&blob, "NoSuchBone", 4.0, [0.0; 4], [0.0, 10.0, 0.0, 0.0], 0).is_err());
}

/// Without cloth bones in the skin (here no skin at all) the generator adds a grid of
/// `Cloth_BN_<region>_*` bones under the parent bone and drives those.
#[test]
fn region_without_cloth_bones_generates_driven_cloth_bones() {
    use havok_native::api;
    let positions: Vec<[f32; 4]> = (0..16).map(|i| [(i % 4) as f32, 0.0, (i / 4) as f32, 0.0]).collect();
    let triangles: Vec<[u32; 3]> =
        (0..3).flat_map(|r| (0..3).flat_map(move |c| { let v = r * 4 + c; [[v, v + 1, v + 4], [v + 1, v + 5, v + 4]] })).collect();
    let region = serde_json::json!({"name": "R", "positions": positions, "triangles": triangles});
    let setup = api::cloth_region_generate(&region.to_string(), "thin_cloth", r#"{"bone_rows": 2, "bone_cols": 2}"#).unwrap();
    let hkx = havok_native::hkx::read_packfile(&api::cloth_bake(&setup).unwrap()).unwrap();
    let bones: Vec<String> = array(member(&find(&hkx, "hkaSkeleton").members, "bones"))
        .iter()
        .map(|b| match member(fields(b), "name") { HkxValue::String { value, .. } => value.clone(), o => panic!("{o:?}") })
        .collect();
    assert_eq!(bones, ["COM", "Cloth_BN_R_A_001", "Cloth_BN_R_A_002", "Cloth_BN_R_B_001", "Cloth_BN_R_B_002"]);
    let pairs = array(member(&find(&hkx, "hclSimpleMeshBoneDeformOperator").members, "triangleBonePairs"));
    let driven: Vec<u32> = pairs.iter().map(|p| as_u32(member(fields(p), "boneOffset")) / 64).collect();
    assert_eq!(driven, [1, 2, 3, 4]);
}
