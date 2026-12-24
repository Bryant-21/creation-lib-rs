//! Block-type categories for the NIF editor's scene tree and add-block menu
//! (port of Python `nif/types.py`).

use crate::schema::NifSchema;

/// `(category, known types)` in fixed order; the first match wins.
pub const BLOCK_CATEGORIES: &[(&str, &[&str])] = &[
    (
        "Scene Nodes",
        &[
            "NiNode", "BSFadeNode", "BSMultiBoundNode", "BSLeafAnimNode", "BSOrderedNode", "BSRangeNode",
            "BSValueNode", "BSBlastNode", "BSDebrisNode", "BSDamageStage", "BSMultiBound",
        ],
    ),
    (
        "Geometry",
        &[
            "BSTriShape", "BSSubIndexTriShape", "BSMeshLODTriShape", "BSDynamicTriShape", "NiTriShape",
            "NiTriStrips", "BSSegmentedTriShape",
        ],
    ),
    (
        "Shader Properties",
        &[
            "BSLightingShaderProperty", "BSEffectShaderProperty", "BSWaterShaderProperty",
            "BSSkyShaderProperty", "BSShaderPPLightingProperty", "BSShaderNoLightingProperty",
        ],
    ),
    ("Material Data", &["BSShaderTextureSet"]),
    ("Alpha/Blending", &["NiAlphaProperty", "NiStencilProperty"]),
    (
        "Extra Data",
        &[
            "NiStringExtraData", "NiIntegerExtraData", "NiFloatExtraData", "NiBooleanExtraData",
            "NiBinaryExtraData", "NiIntegersExtraData", "NiFloatsExtraData", "NiStringsExtraData", "BSXFlags",
            "BSBehaviorGraphExtraData", "BSDecalPlacementVectorExtraData", "BSDistantObjectExtraData",
            "BSInvMarker", "BSBoneLODExtraData", "BSClothExtraData", "BSConnectPoint::Parents",
            "BSConnectPoint::Children", "BSPositionData", "BSFurnitureMarkerNode", "BSWArray", "NiExtraData",
        ],
    ),
    (
        "Animation Controllers",
        &[
            "NiControllerManager", "NiControllerSequence", "NiMultiTargetTransformController",
            "NiTransformController", "NiTransformInterpolator", "NiTransformData", "NiFloatInterpolator",
            "NiFloatData", "NiBlendFloatInterpolator", "NiBlendTransformInterpolator", "NiPoint3Interpolator",
            "NiPoint3Data", "NiBoolInterpolator", "NiBoolData", "NiPSysUpdateCtlr", "NiPSysEmitterCtlr",
            "NiDefaultAVObjectPalette", "NiTextKeyExtraData", "BSLagBoneController",
            "BSProceduralLightningController",
        ],
    ),
    (
        "Skinning",
        &[
            "NiSkinInstance", "NiSkinData", "NiSkinPartition", "BSSkin::Instance", "BSSkin::BoneData",
            "BSDismemberSkinInstance",
        ],
    ),
    (
        "Collision",
        &[
            "bhkCollisionObject", "bhkRigidBody", "bhkRigidBodyT", "bhkBoxShape", "bhkSphereShape",
            "bhkCapsuleShape", "bhkConvexVerticesShape", "bhkMoppBvTreeShape", "bhkCompressedMeshShape",
            "bhkCompressedMeshShapeData", "bhkListShape", "bhkConvexTransformShape", "bhkNiTriStripsShape",
            "bhkSimpleShapePhantom", "bhkBlendCollisionObject", "bhkSPCollisionObject", "bhkPhysicsSystem",
            "bhkRagdollSystem",
        ],
    ),
    (
        "Constraints",
        &[
            "bhkLimitedHingeConstraint", "bhkRagdollConstraint", "bhkHingeConstraint",
            "bhkBallAndSocketConstraint", "bhkStiffSpringConstraint", "bhkBreakableConstraint",
            "bhkMalleableConstraint",
        ],
    ),
    (
        "Particles",
        &[
            "NiParticleSystem", "NiPSysData", "NiPSysEmitter", "NiPSysMeshEmitter", "NiPSysBoxEmitter",
            "NiPSysSphereEmitter", "NiPSysCylinderEmitter", "NiPSysGravityModifier", "NiPSysRotationModifier",
            "NiPSysSpawnModifier", "NiPSysPositionModifier", "NiPSysBoundUpdateModifier", "NiPSysDragModifier",
            "NiPSysColorModifier", "NiPSysGrowFadeModifier", "BSStripParticleSystem",
        ],
    ),
];

fn listed_category(type_name: &str) -> Option<&'static str> {
    BLOCK_CATEGORIES.iter().find(|(_, types)| types.contains(&type_name)).map(|(cat, _)| *cat)
}

/// Known table first; with a schema, then the inheritance chain and the `bhk`/`NiPSys`/`BSPSys`
/// prefixes; otherwise `"Other"`.
pub fn categorize_block_type(type_name: &str, schema: Option<&NifSchema>) -> &'static str {
    if let Some(cat) = listed_category(type_name) {
        return cat;
    }
    if let Some(schema) = schema {
        if let Some(cat) = schema.get_type_hierarchy(type_name).iter().find_map(|a| listed_category(a)) {
            return cat;
        }
        if type_name.starts_with("bhk") {
            return if type_name.contains("Constraint") { "Constraints" } else { "Collision" };
        }
        if type_name.starts_with("NiPSys") || type_name.starts_with("BSPSys") {
            return "Particles";
        }
    }
    "Other"
}
