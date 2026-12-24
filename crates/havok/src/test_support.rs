//! Synthetic Havok files written from our own names and values (the repository ships no game files), and a reader for opt-in checks against the user's own extracted game files.

use std::collections::{BTreeMap, HashMap};

use crate::convert::creature_ragdoll::{
    BoneMappingIr, ConstraintIr, ConstraintKindIr, ConvexHullIr, CreatureRagdollIr, LimitedHingeIr,
    MassPropertiesIr, QsTransformIr, RagdollShapeIr, RigBoneIr, RigSkeletonIr, RigidBodyIr,
    reconstruct_fo4_native_creature_ragdoll_packfile,
};
use crate::error::{HavokError, HavokResult};
use crate::hkx::types::HkxValue;
use crate::hkx::{HkxFile, HkxMember, HkxObject};

/// Reads `<$env_var>/<relative>`; `None` with a skip note when the variable is unset or the file is absent.
pub fn game_file(env_var: &str, relative: &str) -> Option<Vec<u8>> {
    let Some(root) = std::env::var_os(env_var).filter(|root| !root.is_empty()) else {
        eprintln!("{env_var} unset; skipping the check against {relative}");
        return None;
    };
    let path = std::path::Path::new(&root).join(relative);
    match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            eprintln!("{}: {error}; skipping", path.display());
            None
        }
    }
}

/// The `index`th TAG0 file embedded in a NIF's physics or cloth binary data.
pub fn embedded_tag0(bytes: &[u8], index: usize) -> Option<Vec<u8>> {
    let mut found = (4..bytes.len().saturating_sub(4)).filter(|at| &bytes[*at..*at + 4] == b"TAG0").filter_map(|at| {
        let size = (u32::from_be_bytes(bytes[at - 4..at].try_into().unwrap()) & 0x3FFF_FFFF) as usize;
        bytes.get(at - 4..at - 4 + size).map(<[u8]>::to_vec)
    });
    found.nth(index)
}

/// The `index`th packfile in a NIF byte array (u32 length, then the file).
pub fn embedded_packfile(bytes: &[u8], index: usize) -> Option<Vec<u8>> {
    const MAGIC: &[u8] = b"\x57\xE0\xE0\x57\x10\xC0\xC0\x10";
    let mut found = (4..bytes.len().saturating_sub(8)).filter(|at| &bytes[*at..*at + 8] == MAGIC).filter_map(|at| {
        let size = u32::from_le_bytes(bytes[at - 4..at].try_into().unwrap()) as usize;
        bytes.get(at..at + size).map(<[u8]>::to_vec)
    });
    found.nth(index)
}

/// A skinned 4x4-particle cape over five bones, held out flat behind the back with its front row pinned so gravity swings it.
pub fn cape_cloth_hkx() -> Vec<u8> {
    use crate::cloth::rig;
    let translation = |x: f64, y: f64, z: f64| {
        let mut m = rig::IDENTITY;
        (m[0][3], m[1][3], m[2][3]) = (x, y, z);
        rig::to_havok(&m)
    };
    let bones = serde_json::json!([
        {"name": "Pelvis", "parent": -1, "world": translation(0.0, 0.0, 70.0)},
        {"name": "Spine2", "parent": 0, "world": translation(0.0, 0.0, 100.0)},
        {"name": "Cloth_BN_Cape_01", "parent": 1, "world": translation(0.0, -5.0, 95.0)},
        {"name": "LLeg_Thigh", "parent": 0, "world": translation(-6.0, 0.0, 68.0)},
        {"name": "LLeg_Calf", "parent": 3, "world": translation(-7.0, 0.0, 40.0)},
    ]);
    let positions: Vec<[f32; 4]> = (0..16).map(|i| [(i % 4) as f32 * 5.0 - 7.5, -5.0 - (i / 4) as f32 * 5.0, 100.0, 0.0]).collect();
    let triangles: Vec<[u32; 3]> = (0..3).flat_map(|r| (0..3).flat_map(move |c| { let v = r * 4 + c; [[v, v + 1, v + 4], [v + 1, v + 5, v + 4]] })).collect();
    let weights: Vec<serde_json::Value> = (0..16).map(|i| if i < 4 { serde_json::json!([[1, 1.0]]) } else { serde_json::json!([[0, 0.7], [1, 0.3]]) }).collect();
    let region = serde_json::json!({
        "name": "Cape", "positions": positions, "triangles": triangles, "fixed_indices": [0, 1, 2, 3],
        "skin": {"bones": bones, "weights": weights},
    });
    let setup = crate::api::cloth_region_generate(&region.to_string(), "thin_cloth", "{}").expect("cape setup");
    crate::api::cloth_bake(&setup).expect("cape bakes")
}

pub fn icosahedron() -> Vec<[f32; 3]> {
    let phi = (1.0 + 5f32.sqrt()) / 2.0 * 0.1;
    let mut vertices = Vec::new();
    for a in [-0.1, 0.1] {
        for b in [-phi, phi] {
            vertices.extend([[0.0, a, b], [a, b, 0.0], [b, 0.0, a]]);
        }
    }
    vertices
}

pub fn member(name: &str, value: HkxValue) -> HkxMember {
    HkxMember { name: name.to_string(), value }
}

pub fn string(value: &str) -> HkxValue {
    HkxValue::String { value: value.to_string(), is_null: false }
}

pub fn object(class_name: &str, signature: u32, members: Vec<HkxMember>) -> HkxObject {
    HkxObject { name: None, offset: 0, signature, class_name: class_name.to_string(), members }
}

/// Names objects `#0001`.. in order, as the readers do.
pub fn file(class_version: u32, contents_version: &str, mut objects: Vec<HkxObject>) -> HkxFile {
    for (index, object) in objects.iter_mut().enumerate() {
        object.name = Some(format!("#{:04}", index + 1));
    }
    HkxFile::from_tagxml(class_version, contents_version, objects)
}

fn bone(name: &str, parent: Option<usize>, z: f32) -> RigBoneIr {
    RigBoneIr {
        name: name.to_string(),
        parent,
        reference_pose: QsTransformIr { translation: [0.0, 0.0, z], ..QsTransformIr::identity() },
        lock_translation: false,
    }
}

fn box_hull(half: f32) -> RagdollShapeIr {
    let corners = (0..8).map(|i| [if i & 4 == 0 { -half } else { half }, if i & 2 == 0 { -half } else { half }, if i & 1 == 0 { -half } else { half }]);
    let planes = [[1.0, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, -1.0]];
    RagdollShapeIr::ConvexHull(ConvexHullIr {
        vertices: corners.collect(),
        planes: planes.iter().map(|[x, y, z]| [*x, *y, *z, -half]).collect(),
        convex_radius: 0.01,
    })
}

fn body(name: &str, bone: &str, shape: RagdollShapeIr, z: f32) -> RigidBodyIr {
    RigidBodyIr {
        name: name.to_string(),
        ragdoll_bone: bone.to_string(),
        shape,
        world_from_body: QsTransformIr { translation: [0.0, 0.0, z], ..QsTransformIr::identity() },
        mass_properties: MassPropertiesIr { mass: 4.0, center_of_mass: [0.0; 3], inertia_diagonal: [0.3; 3] },
        friction: 0.5,
        restitution: 0.1,
        linear_damping: 0.05,
        angular_damping: 0.1,
        collision_filter_info: 0,
        biped_part: None,
    }
}

/// Five bones (root, pelvis, spine, head, tail); three box bodies joined by limited hinges.
pub fn fo4_rig() -> CreatureRagdollIr {
    let animation_skeleton = RigSkeletonIr {
        name: "TestRig".to_string(),
        bones: vec![
            bone("TestRoot", None, 0.0),
            bone("TestPelvis", Some(0), 40.0),
            bone("TestSpine", Some(1), 15.0),
            bone("TestHead", Some(2), 20.0),
            bone("TestTail", Some(1), -10.0),
        ],
    };
    let ragdoll_skeleton = RigSkeletonIr { name: "TestRigRagdoll".to_string(), bones: animation_skeleton.bones[1..4].iter().cloned().enumerate().map(|(i, mut b)| { b.parent = i.checked_sub(1); b }).collect() };
    let hinge = |name: &str, a: &str, b: &str| ConstraintIr {
        name: name.to_string(),
        body_a: a.to_string(),
        body_b: b.to_string(),
        kind: ConstraintKindIr::LimitedHinge(LimitedHingeIr {
            frame_a: QsTransformIr::identity(),
            frame_b: QsTransformIr::identity(),
            min_angle: -0.6,
            max_angle: 0.4,
            max_friction_torque: 2.0,
        }),
    };
    CreatureRagdollIr {
        name: "TestRig Ragdoll".to_string(),
        bodies: vec![
            body("TestPelvisBody", "TestPelvis", box_hull(0.12), 0.4),
            body("TestSpineBody", "TestSpine", box_hull(0.1), 0.55),
            body("TestHeadBody", "TestHead", box_hull(0.08), 0.75),
        ],
        constraints: vec![hinge("TestPelvisSpine", "TestPelvisBody", "TestSpineBody"), hinge("TestSpineHead", "TestSpineBody", "TestHeadBody")],
        mappings: ["TestPelvis", "TestSpine", "TestHead"]
            .iter()
            .map(|name| BoneMappingIr { ragdoll_bone: name.to_string(), animation_bone: name.to_string(), ragdoll_from_animation: QsTransformIr::identity() })
            .collect(),
        animation_skeleton,
        ragdoll_skeleton,
    }
}

/// [`fo4_rig`] as a FO4 `skeleton.hkx`: animation and ragdoll skeletons, `hknpPhysicsSceneData`, `hknpRagdollData` and both skeleton mappers.
pub fn fo4_skeleton_hkx() -> Vec<u8> {
    reconstruct_fo4_native_creature_ragdoll_packfile(&fo4_rig()).expect("test rig packs")
}

/// A FO76 `characters\*.hkx` behavior character as Havok 2015 TAG0. `hkbCharacterData` reaches its foot IK and mirrored-skeleton infos only through `propertySheets`, and the property values are bone weight arrays.
pub fn fo76_character_tag0() -> Vec<u8> {
    write_tag0(&fo76_character()).expect("synthetic character writes")
}

pub fn fo4_character_hkx() -> Vec<u8> {
    crate::api::havok_convert_bytes(&fo76_character_tag0(), "fo4").expect("synthetic character converts")
}

pub fn fo76_character() -> HkxFile {
    use HkxValue::{Array, F32, F32List, I8, I16, I32, Pointer, U8, U16, U32};
    let referenced = |mut members: Vec<HkxMember>| {
        members.splice(0..0, [member("memSizeAndFlags", U16(0)), member("refCount", I16(0))]);
        members
    };
    let named_variant = HkxValue::Object(vec![member("name", string("hkbCharacterData")), member("className", string("hkbCharacterData")), member("variant", Pointer(Some(1)))]);
    let property_info = HkxValue::Object(vec![member("role", HkxValue::Object(vec![member("role", I16(0)), member("flags", I16(0))])), member("type", I8(7))]);
    let leg = |hip: i16| {
        HkxValue::Object(vec![
            member("kneeAxisLS", F32List(vec![0.0, 0.0, -1.0, 0.0])),
            member("footEndLS", F32List(vec![0.0; 4])),
            member("footPlantedAnkleHeightMS", F32(5.0)),
            member("footRaisedAnkleHeightMS", F32(8.0)),
            member("maxAnkleHeightMS", F32(80.0)),
            member("minAnkleHeightMS", F32(-40.0)),
            member("maxKneeAngleDegrees", F32(170.0)),
            member("minKneeAngleDegrees", F32(10.0)),
            member("hipIndex", I16(hip)),
            member("kneeIndex", I16(hip + 1)),
            member("ankleIndex", I16(hip + 2)),
        ])
    };
    let weights = |values: Vec<f32>| {
        object(
            "hkbBoneWeightArray",
            0,
            referenced(vec![member("variableBindingSet", Pointer(None)), member("boneWeights", Array(values.into_iter().map(F32).collect()))]),
        )
    };
    let skin = |mesh: &str| HkxValue::Object(vec![member("fileName", string("CharacterAssets\\TestRig.hkt")), member("meshName", string(mesh))]);
    file(
        11,
        "hk_2015.1.0-r1",
        vec![
            object("hkRootLevelContainer", 0, vec![member("namedVariants", Array(vec![named_variant]))]),
            object(
                "hkbCharacterData",
                0,
                referenced(vec![
                    member("modelUpMS", F32List(vec![0.0, 0.0, 1.0, 0.0])),
                    member("modelForwardMS", F32List(vec![0.0, 1.0, 0.0, 0.0])),
                    member("modelRightMS", F32List(vec![1.0, 0.0, 0.0, 0.0])),
                    member("characterPropertyInfos", Array(vec![property_info.clone(), property_info])),
                    member("characterPropertyValues", Pointer(Some(2))),
                    member("stringData", Pointer(Some(3))),
                    member("scale", F32(1.0)),
                    member("numHands", I16(0)),
                    member("propertySheets", Array(vec![Pointer(Some(4)), Pointer(Some(5))])),
                ]),
            ),
            object(
                "hkbVariableValueSet",
                0,
                referenced(vec![
                    member("wordVariableValues", Array(vec![HkxValue::Object(vec![member("value", I32(0))]), HkxValue::Object(vec![member("value", I32(1))])])),
                    member("variantVariableValues", Array(vec![Pointer(Some(6)), Pointer(Some(7))])),
                ]),
            ),
            object(
                "hkbCharacterStringData",
                5,
                referenced(vec![
                    member("skinNames", Array(vec![skin("Body"), skin("Eyes")])),
                    member("characterPropertyNames", Array(vec![string("TestNoWeights"), string("TestUpperWeights")])),
                    member("name", string("TestCreature")),
                    member("rigName", string("CharacterAssets\\TestRig.hkt")),
                    member("ragdollName", string("CharacterAssets\\TestRig.hkt")),
                    member("behaviorFilename", string("Behaviors\\TestCreatureRootBehavior.hkx")),
                ]),
            ),
            object(
                "hkbFootIkDriverInfo",
                1,
                referenced(vec![
                    member("legs", Array(vec![leg(1), leg(4)])),
                    member("raycastDistanceUp", F32(50.0)),
                    member("raycastDistanceDown", F32(120.0)),
                    member("collisionFilterInfo", U32(3)),
                    member("keepSourceFootEndAboveGround", U8(1)),
                ]),
            ),
            object(
                "hkbMirroredSkeletonInfo",
                1,
                referenced(vec![member("mirrorAxis", F32List(vec![1.0, 0.0, 0.0, 0.0])), member("bonePairMap", Array([0, 1, 2, 3, 4, 5, 6].map(I16).to_vec()))]),
            ),
            weights(vec![0.0; 7]),
            weights(vec![0.0, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0]),
        ],
    )
}

/// Types are inferred from the values, so the file describes our own layout, not any game's.
#[derive(Debug, Clone, PartialEq)]
enum Shape {
    Prim(&'static str),
    Math(&'static str, usize),
    Str,
    Ptr,
    Array(Option<Box<Shape>>),
    Struct { class: Option<(String, i64)>, fields: Vec<(String, Shape)> },
}

const PRIMS: &[(&str, u8, bool, usize)] = &[
    ("hkBool", 2, false, 1),
    ("hkInt8", 4, true, 1),
    ("hkUint8", 4, false, 1),
    ("hkInt16", 4, true, 2),
    ("hkUint16", 4, false, 2),
    ("hkInt32", 4, true, 4),
    ("hkUint32", 4, false, 4),
    ("hkInt64", 4, true, 8),
    ("hkUint64", 4, false, 8),
    ("hkReal", 5, true, 4),
    ("char", 4, true, 1),
];

fn invalid(message: impl Into<String>) -> HavokError {
    HavokError::InvalidInput(message.into())
}

fn shape_of(value: &HkxValue) -> HavokResult<Shape> {
    Ok(match value {
        HkxValue::Bool(_) => Shape::Prim("hkBool"),
        HkxValue::I8(_) => Shape::Prim("hkInt8"),
        HkxValue::U8(_) => Shape::Prim("hkUint8"),
        HkxValue::I16(_) => Shape::Prim("hkInt16"),
        HkxValue::U16(_) => Shape::Prim("hkUint16"),
        HkxValue::I32(_) => Shape::Prim("hkInt32"),
        HkxValue::U32(_) => Shape::Prim("hkUint32"),
        HkxValue::I64(_) => Shape::Prim("hkInt64"),
        HkxValue::U64(_) => Shape::Prim("hkUint64"),
        HkxValue::F32(_) => Shape::Prim("hkReal"),
        HkxValue::F32List(values) => match values.len() {
            4 => Shape::Math("hkVector4", 16),
            12 => Shape::Math("hkQsTransform", 48),
            16 => Shape::Math("hkTransform", 64),
            n => return Err(invalid(format!("no TAG0 math type holds {n} floats"))),
        },
        HkxValue::String { .. } => Shape::Str,
        HkxValue::Pointer(_) => Shape::Ptr,
        HkxValue::Array(values) => Shape::Array(values.iter().map(shape_of).try_fold(None::<Shape>, |acc, shape| {
            let shape = shape?;
            match acc {
                None => Ok(Some(shape)),
                Some(acc) => merge(acc, shape).map(Some),
            }
        })?.map(Box::new)),
        HkxValue::Object(members) => struct_shape(None, members)?,
        HkxValue::TypedObject { class_name, members } => struct_shape(Some((class_name.clone(), 0)), members)?,
        other => return Err(invalid(format!("synthetic TAG0 cannot hold {other:?}"))),
    })
}

fn struct_shape(class: Option<(String, i64)>, members: &[HkxMember]) -> HavokResult<Shape> {
    let fields = members.iter().map(|m| Ok((m.name.clone(), shape_of(&m.value)?))).collect::<HavokResult<_>>()?;
    Ok(Shape::Struct { class, fields })
}

/// Elements of one array share a type: an empty array takes its sibling's element type.
fn merge(a: Shape, b: Shape) -> HavokResult<Shape> {
    match (a, b) {
        (Shape::Array(None), other @ Shape::Array(_)) | (other @ Shape::Array(_), Shape::Array(None)) => Ok(other),
        (Shape::Array(Some(a)), Shape::Array(Some(b))) => Ok(Shape::Array(Some(Box::new(merge(*a, *b)?)))),
        (Shape::Struct { class, fields: a }, Shape::Struct { fields: b, .. }) if a.len() == b.len() && a.iter().zip(&b).all(|(x, y)| x.0 == y.0) => {
            let fields = a.into_iter().zip(b).map(|((name, x), (_, y))| Ok((name, merge(x, y)?))).collect::<HavokResult<_>>()?;
            Ok(Shape::Struct { class, fields })
        }
        (a, b) if a == b => Ok(a),
        (a, b) => Err(invalid(format!("array elements differ: {a:?} vs {b:?}"))),
    }
}

struct TypeDef {
    name: String,
    format: Option<u64>,
    subtype: usize,
    version: Option<i64>,
    size: usize,
    align: usize,
    fields: Vec<(String, usize, usize)>,
}

#[derive(Default)]
struct Tag0Writer {
    types: Vec<TypeDef>,
    interned: HashMap<String, usize>,
    /// (kind, type, offset, count); index 0 is the null item.
    items: Vec<(u8, usize, usize, usize)>,
    data: Vec<u8>,
    patches: BTreeMap<usize, Vec<u32>>,
}

impl Tag0Writer {
    fn intern(&mut self, key: String, def: impl FnOnce(&mut Self) -> TypeDef) -> usize {
        if let Some(id) = self.interned.get(&key) {
            return *id;
        }
        let def = def(self);
        self.types.push(def);
        self.interned.insert(key, self.types.len() - 1);
        self.types.len() - 1
    }

    /// Type id, size and alignment of `shape`.
    fn type_of(&mut self, shape: &Shape) -> (usize, usize, usize) {
        let simple = |name: &str, format: Option<u64>, subtype, size| TypeDef { name: name.to_string(), format, subtype, version: None, size, align: size.min(16), fields: Vec::new() };
        let id = match shape {
            Shape::Prim(name) => {
                let (_, kind, signed, size) = *PRIMS.iter().find(|p| p.0 == *name).unwrap();
                let format = match kind {
                    5 => 5 | 1 << 9 | 8 << 11 | 23 << 16,
                    kind => u64::from(kind) | u64::from(signed) << 9 | (size as u64 * 8) << 10,
                };
                self.intern(name.to_string(), |_| simple(name, Some(format), 0, size))
            }
            Shape::Math(name, size) => self.intern(name.to_string(), |_| simple(name, None, 0, *size)),
            Shape::Str => self.intern("hkStringPtr".into(), |_| simple("hkStringPtr", Some(3), 0, 8)),
            Shape::Ptr => self.intern("T*".into(), |_| simple("T*", Some(6), 0, 8)),
            Shape::Array(element) => {
                let element = element.as_deref().cloned().unwrap_or(Shape::Prim("hkUint8"));
                let (element_id, _, _) = self.type_of(&element);
                self.intern(format!("hkArray<{element_id}>"), |_| simple("hkArray", Some(8), element_id, 16))
            }
            Shape::Struct { class, fields } => {
                let laid: Vec<_> = fields.iter().map(|(name, shape)| (name.clone(), self.type_of(shape))).collect();
                let (mut at, mut align) = (0usize, 1usize);
                let mut placed = Vec::new();
                for (name, (id, size, field_align)) in laid {
                    at = at.next_multiple_of(field_align);
                    placed.push((name, id, at));
                    at += size;
                    align = align.max(field_align);
                }
                let size = at.next_multiple_of(align).max(1);
                let (name, version) = class.clone().map_or(("hkStruct".to_string(), None), |(n, v)| (n, Some(v)));
                let key = format!("{name}/{version:?}/{placed:?}");
                self.intern(key, |_| TypeDef { name, format: Some(7), subtype: 0, version, size, align, fields: placed })
            }
        };
        (id, self.types[id].size, self.types[id].align)
    }

    fn alloc(&mut self, size: usize, align: usize) -> usize {
        let at = self.data.len().next_multiple_of(align.max(16));
        self.data.resize(at + size, 0);
        at
    }

    fn patch(&mut self, type_id: usize, at: usize) {
        self.patches.entry(type_id).or_default().push(at as u32);
    }

    fn write(&mut self, value: &HkxValue, shape: &Shape, at: usize) -> HavokResult<()> {
        let (type_id, _, _) = self.type_of(shape);
        let scalar = match value {
            HkxValue::Bool(v) => Some(vec![u8::from(*v)]),
            HkxValue::I8(v) => Some(v.to_le_bytes().to_vec()),
            HkxValue::U8(v) => Some(v.to_le_bytes().to_vec()),
            HkxValue::I16(v) => Some(v.to_le_bytes().to_vec()),
            HkxValue::U16(v) => Some(v.to_le_bytes().to_vec()),
            HkxValue::I32(v) => Some(v.to_le_bytes().to_vec()),
            HkxValue::U32(v) => Some(v.to_le_bytes().to_vec()),
            HkxValue::I64(v) => Some(v.to_le_bytes().to_vec()),
            HkxValue::U64(v) => Some(v.to_le_bytes().to_vec()),
            HkxValue::F32(v) => Some(v.to_le_bytes().to_vec()),
            HkxValue::F32List(values) => Some(values.iter().flat_map(|v| v.to_le_bytes()).collect()),
            _ => None,
        };
        if let Some(bytes) = scalar {
            self.data[at..at + bytes.len()].copy_from_slice(&bytes);
            return Ok(());
        }
        match (value, shape) {
            (HkxValue::String { is_null: true, .. }, _) | (HkxValue::Pointer(None), _) => {}
            (HkxValue::String { value, .. }, _) => {
                let char_type = self.type_of(&Shape::Prim("char")).0;
                let bytes = [value.as_bytes(), &[0]].concat();
                let block = self.alloc(bytes.len(), 1);
                self.data[block..block + bytes.len()].copy_from_slice(&bytes);
                self.items.push((2, char_type, block, bytes.len()));
                let item = self.items.len() - 1;
                self.data[at..at + 4].copy_from_slice(&(item as u32).to_le_bytes());
                self.patch(type_id, at);
            }
            (HkxValue::Pointer(Some(object)), _) => {
                self.data[at..at + 4].copy_from_slice(&(*object as u32 + 1).to_le_bytes());
                self.patch(type_id, at);
            }
            (HkxValue::Array(values), Shape::Array(Some(element))) if !values.is_empty() => {
                let (element_id, stride, align) = self.type_of(element);
                let block = self.alloc(stride * values.len(), align);
                self.items.push((2, element_id, block, values.len()));
                let item = self.items.len() - 1;
                self.data[at..at + 4].copy_from_slice(&(item as u32).to_le_bytes());
                self.patch(type_id, at);
                for (index, value) in values.iter().enumerate() {
                    self.write(value, element, block + index * stride)?;
                }
            }
            (HkxValue::Array(_), _) => {}
            (HkxValue::Object(members) | HkxValue::TypedObject { members, .. }, Shape::Struct { fields, .. }) => {
                let offsets: Vec<usize> = self.types[type_id].fields.iter().map(|f| f.2).collect();
                for ((member, (_, field_shape)), offset) in members.iter().zip(fields).zip(offsets) {
                    self.write(&member.value, field_shape, at + offset)?;
                }
            }
            (value, shape) => return Err(invalid(format!("value {value:?} does not fit {shape:?}"))),
        }
        Ok(())
    }
}

fn vle(out: &mut Vec<u8>, value: u64) {
    match value {
        0..0x80 => out.push(value as u8),
        0x80..0x4000 => out.extend_from_slice(&(0x8000 | value as u16).to_be_bytes()),
        0x4000..0x20_0000 => out.extend_from_slice(&(0xC0_0000 | value as u32).to_be_bytes()[1..]),
        _ => out.extend_from_slice(&(0xE000_0000 | value as u32).to_be_bytes()),
    }
}

fn hff(tag: &[u8; 4], leaf: bool, mut content: Vec<u8>) -> Vec<u8> {
    content.resize(content.len().next_multiple_of(4), 0);
    let size = (8 + content.len()) as u32 | if leaf { 0x4000_0000 } else { 0 };
    [size.to_be_bytes().as_slice(), tag, &content].concat()
}

/// Writes `hkx` as a Havok 2015 TAG0 file that [`crate::hkx::parse_tagfile`] reads back to the same objects. Every object needs at least one member (the reader skips memberless items).
pub fn write_tag0(hkx: &HkxFile) -> HavokResult<Vec<u8>> {
    let mut w = Tag0Writer { types: vec![TypeDef { name: String::new(), format: None, subtype: 0, version: None, size: 0, align: 0, fields: Vec::new() }], items: vec![(0, 0, 0, 0)], ..Default::default() };
    let mut roots = Vec::new();
    for object in hkx.objects() {
        if object.members.is_empty() {
            return Err(invalid(format!("{} has no members", object.class_name)));
        }
        let shape = struct_shape(Some((object.class_name.clone(), i64::from(object.signature))), &object.members)?;
        let (type_id, size, align) = w.type_of(&shape);
        let at = w.alloc(size, align);
        w.items.push((1, type_id, at, 1));
        roots.push((shape, at));
    }
    for (object, (shape, at)) in hkx.objects().iter().zip(roots) {
        w.write(&HkxValue::Object(object.members.clone()), &shape, at)?;
    }

    let (mut type_strings, mut field_strings) = (Vec::<String>::new(), Vec::<String>::new());
    let sid = |table: &mut Vec<String>, name: &str| match table.iter().position(|s| s == name) {
        Some(i) => i as u64,
        None => {
            table.push(name.to_string());
            table.len() as u64 - 1
        }
    };
    let (mut tnam, mut tbod) = (Vec::new(), Vec::new());
    vle(&mut tnam, w.types.len() as u64);
    for (id, t) in w.types.iter().enumerate().skip(1) {
        vle(&mut tnam, sid(&mut type_strings, &t.name));
        vle(&mut tnam, 0);
        let optbits = u64::from(t.format.is_some()) | u64::from(t.subtype != 0) << 1 | u64::from(t.version.is_some()) << 2 | 0x08 | u64::from(!t.fields.is_empty()) << 5;
        for value in [id as u64, 0, optbits] {
            vle(&mut tbod, value);
        }
        if let Some(format) = t.format {
            vle(&mut tbod, format);
        }
        if t.subtype != 0 {
            vle(&mut tbod, t.subtype as u64);
        }
        if let Some(version) = t.version {
            vle(&mut tbod, if version < 0 { ((-version - 1) as u64) << 1 | 1 } else { (version as u64) << 1 });
        }
        vle(&mut tbod, t.size as u64);
        vle(&mut tbod, t.align as u64);
        if !t.fields.is_empty() {
            vle(&mut tbod, t.fields.len() as u64);
            for (name, type_id, offset) in &t.fields {
                for value in [sid(&mut field_strings, name), 0, *offset as u64, *type_id as u64] {
                    vle(&mut tbod, value);
                }
            }
        }
    }
    let strings = |table: &[String]| table.iter().flat_map(|s| [s.as_bytes(), &[0]].concat()).collect::<Vec<u8>>();
    let items: Vec<u8> = w.items.iter().flat_map(|&(kind, ty, at, count)| [(u32::from(kind) << 28) | ty as u32, at as u32, count as u32]).flat_map(u32::to_le_bytes).collect();
    let ptch: Vec<u8> = w.patches.iter().flat_map(|(ty, sites)| [vec![*ty as u32, sites.len() as u32], sites.clone()].concat()).flat_map(u32::to_le_bytes).collect();
    w.data.resize(w.data.len().next_multiple_of(16), 0);
    let tag0 = [
        hff(b"SDKV", true, b"20150100".to_vec()),
        hff(b"DATA", true, w.data),
        hff(b"TYPE", false, [hff(b"TSTR", true, strings(&type_strings)), hff(b"TNAM", true, tnam), hff(b"FSTR", true, strings(&field_strings)), hff(b"TBOD", true, tbod)].concat()),
        hff(b"INDX", false, [hff(b"ITEM", true, items), hff(b"PTCH", true, ptch)].concat()),
    ]
    .concat();
    Ok(hff(b"TAG0", false, tag0))
}
