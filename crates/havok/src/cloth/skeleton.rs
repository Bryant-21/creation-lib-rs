#[derive(Debug, Clone, PartialEq)]
pub struct ClothBone {
    pub name: String,
    pub position: [f32; 4],
    pub parent_bone: String,
}

pub fn generate_cloth_bones(
    bone_names: &[String],
    bone_positions: &[[f32; 4]],
    parent_bone: &str,
) -> Vec<ClothBone> {
    bone_names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let pos = bone_positions.get(i).copied().unwrap_or([0.0; 4]);
            ClothBone {
                name: name.clone(),
                position: pos,
                parent_bone: parent_bone.to_string(),
            }
        })
        .collect()
}

pub fn generate_bones_from_particles(
    particle_positions: &[[f32; 4]],
    bone_prefix: &str,
    rows: usize,
    cols: usize,
    parent_bone: &str,
) -> Vec<ClothBone> {
    let n_bones = rows * cols;
    let n_particles = particle_positions.len();
    if n_particles == 0 || n_bones == 0 {
        return Vec::new();
    }

    let particles_per_bone = (n_particles / n_bones).max(1);
    let mut bones = Vec::with_capacity(n_bones);
    let mut bi = 0usize;

    for ri in 0..rows {
        let rl = char::from(b'A' + ri as u8);
        for ci in 0..cols {
            let name = format!("{bone_prefix}_{rl}_{:03}", ci + 1);
            let start = bi * particles_per_bone;
            let end = (start + particles_per_bone).min(n_particles);

            let pos = if start < n_particles {
                let subset = &particle_positions[start..end];
                let cx = subset.iter().map(|p| p[0]).sum::<f32>() / subset.len() as f32;
                let cy = subset.iter().map(|p| p[1]).sum::<f32>() / subset.len() as f32;
                let cz = subset.iter().map(|p| p[2]).sum::<f32>() / subset.len() as f32;
                [cx, cy, cz, 0.0]
            } else {
                bones
                    .last()
                    .map(|b: &ClothBone| b.position)
                    .unwrap_or([0.0; 4])
            };

            bones.push(ClothBone {
                name,
                position: pos,
                parent_bone: parent_bone.to_string(),
            });
            bi += 1;
        }
    }

    bones
}

pub fn bones_to_transform_set(bones: &[ClothBone]) -> (Vec<String>, Vec<[f32; 4]>) {
    let names = bones.iter().map(|b| b.name.clone()).collect();
    let positions = bones.iter().map(|b| b.position).collect();
    (names, positions)
}

/// Bones of the vanilla FO4 human skeleton: every bone name in at least 100 of the 412 vanilla cloth
/// skeletons that no vanilla cloth drives. Skin bones outside this list are cloth bones.
pub const FO4_HUMAN_SKELETON_BONES: &[&str] = &[
    "AnimObjectA",
    "AnimObjectB",
    "AnimObjectL1",
    "AnimObjectL2",
    "AnimObjectL3",
    "AnimObjectR1",
    "AnimObjectR2",
    "AnimObjectR3",
    "Belly_skin",
    "COM",
    "Camera",
    "Camera CTRL",
    "Camera Control",
    "Chest",
    "Chest_Rear_Skin",
    "Chest_Upper_skin",
    "Chest_skin",
    "FOV_CTRL",
    "FOV_ExposeTransform",
    "Face_skin",
    "Head",
    "Head_skin",
    "LArm_Collarbone",
    "LArm_CollarboneGizmo",
    "LArm_Collarbone_skin",
    "LArm_ExposeTransform",
    "LArm_Finger11",
    "LArm_Finger12",
    "LArm_Finger13",
    "LArm_Finger21",
    "LArm_Finger22",
    "LArm_Finger23",
    "LArm_Finger31",
    "LArm_Finger32",
    "LArm_Finger33",
    "LArm_Finger41",
    "LArm_Finger42",
    "LArm_Finger43",
    "LArm_Finger51",
    "LArm_Finger52",
    "LArm_Finger53",
    "LArm_ForeArm1",
    "LArm_ForeArm1Gizmo",
    "LArm_ForeArm1_skin",
    "LArm_ForeArm2",
    "LArm_ForeArm2_skin",
    "LArm_ForeArm3",
    "LArm_ForeArm3_skin",
    "LArm_ForeArmExposeTransform",
    "LArm_Hand",
    "LArm_HandGizmo",
    "LArm_ShoulderFat_skin",
    "LArm_UpperArm",
    "LArm_UpperArmGizmo",
    "LArm_UpperArmRef",
    "LArm_UpperArm_skin",
    "LArm_UpperFat_skin",
    "LArm_UpperTwist1",
    "LArm_UpperTwist1_skin",
    "LArm_UpperTwist2",
    "LArm_UpperTwist2_skin",
    "LBreast_skin",
    "LButtFat_skin",
    "LLeg_Calf",
    "LLeg_Calf_Low_skin",
    "LLeg_Calf_skin",
    "LLeg_Foot",
    "LLeg_Foot_IK_REF",
    "LLeg_KneeVector_AimAt",
    "LLeg_KneeVector_CTRL",
    "LLeg_Thigh",
    "LLeg_Thigh_Fat_skin",
    "LLeg_Thigh_Low_skin",
    "LLeg_Thigh_skin",
    "LLeg_Toe1",
    "LLeg_Toe1_FK",
    "LToe_ConstDummy",
    "L_Collarbone_Ref",
    "L_Platform_OFFSET",
    "L_RibHelper",
    "L_Scapula_ExposeTransform",
    "Neck",
    "Neck1_skin",
    "Neck_Low_skin",
    "Neck_skin",
    "Pelvis",
    "Pelvis_Rear_skin",
    "Pelvis_skin",
    "PipboyBone",
    "PipboyBoneEnd",
    "PipboyBoneTarget",
    "PipboyRoot",
    "PipboyUpNode",
    "PipboyUpNodeCTRL",
    "RArm_Collarbone",
    "RArm_CollarboneGizmo",
    "RArm_Collarbone_skin",
    "RArm_ExposeTransform",
    "RArm_Finger11",
    "RArm_Finger12",
    "RArm_Finger13",
    "RArm_Finger21",
    "RArm_Finger22",
    "RArm_Finger23",
    "RArm_Finger31",
    "RArm_Finger32",
    "RArm_Finger33",
    "RArm_Finger41",
    "RArm_Finger42",
    "RArm_Finger43",
    "RArm_Finger51",
    "RArm_Finger52",
    "RArm_Finger53",
    "RArm_ForeArm1",
    "RArm_ForeArm1Gizmo",
    "RArm_ForeArm1_skin",
    "RArm_ForeArm2",
    "RArm_ForeArm2_skin",
    "RArm_ForeArm3",
    "RArm_ForeArm3_skin",
    "RArm_Hand",
    "RArm_HandGizmo",
    "RArm_ShoulderFat_skin",
    "RArm_UpperArm",
    "RArm_UpperArmGizmo",
    "RArm_UpperArmRef",
    "RArm_UpperArm_skin",
    "RArm_UpperFat_skin",
    "RArm_UpperTwist1",
    "RArm_UpperTwist1_skin",
    "RArm_UpperTwist2",
    "RArm_UpperTwist2_skin",
    "RBreast_skin",
    "RButtFat_skin",
    "RLeg_Calf",
    "RLeg_Calf_Low_skin",
    "RLeg_Calf_skin",
    "RLeg_Foot",
    "RLeg_Foot_R_Platform_REF",
    "RLeg_KneeVector_AimAt",
    "RLeg_KneeVector_CTRL",
    "RLeg_Thigh",
    "RLeg_Thigh_Fat_skin",
    "RLeg_Thigh_Low_skin",
    "RLeg_Thigh_skin",
    "RLeg_Toe1",
    "RLeg_Toe1_ConstDummy",
    "RLeg_Toe1_FK",
    "R_Collarbone_Ref",
    "R_Platform_OFFSET",
    "R_RibHelper",
    "R_Scapula_ExposeTransform",
    "Root",
    "Spine1",
    "Spine1_Rear_skin",
    "Spine1_skin",
    "Spine2",
    "Spine2_Rear_skin",
    "Spine2_skin",
    "UpperBelly_skin",
    "Weapon",
    "WeaponBolt",
    "WeaponBoltLeft",
    "WeaponExtra1",
    "WeaponExtra1Left",
    "WeaponExtra2",
    "WeaponExtra2Left",
    "WeaponExtra3",
    "WeaponExtra3Left",
    "WeaponIKTargetL",
    "WeaponIKTargetLMirror",
    "WeaponIKTargetR",
    "WeaponIKTargetRMirror",
    "WeaponLeft",
    "WeaponMagazine",
    "WeaponMagazineChild1",
    "WeaponMagazineChild1Left",
    "WeaponMagazineChild2",
    "WeaponMagazineChild2Left",
    "WeaponMagazineChild3",
    "WeaponMagazineChild3Left",
    "WeaponMagazineChild4",
    "WeaponMagazineChild4Left",
    "WeaponMagazineChild5",
    "WeaponMagazineChild5Left",
    "WeaponMagazineLeft",
    "WeaponOptics1",
    "WeaponOptics1Left",
    "WeaponOptics2",
    "WeaponOptics2Left",
    "WeaponTrigger",
    "WeaponTriggerLeft",
];

pub fn is_fo4_human_bone(name: &str) -> bool {
    FO4_HUMAN_SKELETON_BONES
        .iter()
        .any(|b| b.eq_ignore_ascii_case(name))
}
