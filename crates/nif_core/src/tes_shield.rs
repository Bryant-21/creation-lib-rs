use crate::model::{NifFile, NifValue};

pub const SKYRIM_ROTATIONS: [[f32; 4]; 2] = [
    [-0.07553644, 0.9568899, 0.06795148, 0.27209347],
    [-0.09666765, 0.99212945, 0.039611034, 0.069002464],
];
pub const OBLIVION_ROTATION: [f32; 4] = [-0.7933451, -0.09660422, 0.312031, -0.5137188];
/// FO4's WeaponLeft bind on LArm_Hand, the same in both human `skeleton.nif`s. FO4's 1HM clips key WeaponLeft for
/// no item and a shield plays them wherever its set has no clip, so a Skyrim shield hangs on LArm_Hand with this
/// bind baked into its basis, as Oblivion's hang on an arm bone.
pub const WEAPON_LEFT_BIND: ([f32; 4], [f32; 3]) =
    ([-0.048758, -0.702732, -0.709198, -0.028799], [6.743556, -3.484691, -0.176368]);
/// The turn that seats an Oblivion bow (authored on Torch) under FO4's WeaponLeft, and a staff (on Weapon) under
/// WEAPON, as Oblivion holds them: measured in each hand's knuckle frame, the same in first and third person.
pub const OBLIVION_BOW_BASIS: [f32; 4] = [-0.1224558, 0.9843618, -0.0138409, -0.1258754];
pub const OBLIVION_STAFF_BASIS: [f32; 4] = [-0.1215968, 0.9901366, 0.0063878, 0.0693030];
/// Oblivion melee meshes take FO4's melee axes so FO4's leftover clips hold them as FO4's weapons. Both games run
/// the blade along +Y, flat on Z, but Oblivion faces an axe or hammer head +X and FO4 -X: half a turn round the blade.
pub const OBLIVION_MELEE_BASIS: [f32; 4] = [0.0, 1.0, 0.0, 0.0];

fn attachment(nif: &NifFile) -> Option<(usize, &str)> {
    nif.blocks.iter().find_map(|block| {
        if block.type_name != "NiStringExtraData" || block.get_field("Name") != Some(&NifValue::String("Prn".into())) {
            return None;
        }
        let Some(NifValue::String(parent)) = block.get_field("String Data") else {
            return None;
        };
        Some((block.block_id, parent.as_str()))
    })
}

pub(crate) fn has_attachment(nif: &NifFile) -> bool {
    attachment(nif).is_some()
}

pub fn is_shield(nif: &NifFile) -> bool {
    attachment(nif).is_some_and(|(_, parent)| parent.eq_ignore_ascii_case("SHIELD") || parent == "Bip01 L ForearmTwist")
}

pub(crate) fn rigid_wearable_parent(nif: &NifFile) -> Option<&str> {
    if nif.blocks.iter().any(|b| matches!(b.type_name.as_str(), "NiSkinInstance" | "BSDismemberSkinInstance")) { return None; }
    let (_, parent) = attachment(nif)?;
    (matches!(parent, "Bip01 Head" | "Bip01 Neck" | "Bip01 Neck1") || parent.starts_with("Bip01 ") && parent.contains(" Finger")).then_some(parent)
}

fn as_skin(transform: crate::operations::nif_file_ext::Transform) -> crate::skin::source::SkinTransform {
    crate::skin::source::SkinTransform { translation: transform.translation.map(|v| v as f32), rotation: transform.rotation.map(|row| row.map(|v| v as f32)), scale: transform.scale as f32 }
}

/// A `Matrix33` holds the rotation as it is (the readers and the writer transpose only the on-disk
/// `m11`..`m33`); written transposed, a ring's hole would run across its finger instead of along it.
fn transform_value(transform: crate::skin::source::SkinTransform) -> NifValue {
    NifValue::Struct(indexmap::IndexMap::from([
        ("Translation".into(), NifValue::Vec3(transform.translation)),
        ("Rotation".into(), NifValue::Matrix33(transform.rotation)),
        ("Scale".into(), NifValue::Float(transform.scale as f64)),
    ]))
}

pub(crate) fn skin_oblivion_attachment(nif: &mut NifFile, skeleton: &NifFile) -> Result<(), String> {
    let parent = rigid_wearable_parent(nif).ok_or("Not a rigid Oblivion wearable")?.to_owned();
    let (marker, _) = attachment(nif).unwrap();
    let source_bone = skeleton.blocks.iter().find(|block| matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == &parent))
        .ok_or_else(|| format!("Oblivion wearable attachment bone {parent} is missing"))?;
    let mut bone_world = as_skin(skeleton.world_transform(source_bone.block_id));
    // Head gear is authored in raw FaceGen head space, like the heads its `.egm` morphs it with: model axes at the
    // head bone, not the bone's own axes. A ring is in its finger bone's (its hole runs along the finger).
    if parent == "Bip01 Head" {
        bone_world.rotation = crate::skin::source::SkinTransform::identity().rotation;
    }
    skin_rigid_to_bone(nif, parent, bone_world)?;
    nif.remove_blocks(&[marker]);
    Ok(())
}

/// FNV/FO3 head space (the FaceGen head's raw vertices, in which rigid hats are authored) to FO4 model space, per
/// axis `(scale, offset)`: the FNV head's full extent fitted onto the FO4 heads'. A face-only fit leaves the crown
/// low and the rear short, so a hat sinks into any FO4 head.
const LEGACY_HEAD_FRAME: [(f32, f32); 3] = [(1.048, 0.0), (1.032, -1.26), (1.041, 116.49)];
/// The face phase's own frame (mean of its male and female fits), which places an NPC's FaceGen face. Glasses,
/// goggles and masks take it: under the whole-head frame they sit 0.7 back and 0.8 up and cut into the eyes.
const LEGACY_FACE_FRAME: [(f32, f32); 3] = [(0.96, -0.01), (0.99, -0.33), (0.98, 116.04)];

/// Where a source game's raw head space (its hats' authoring space) lands in FO4 model space: the whole-head frame
/// over the skull, the face frame in front of the face below the crown, blended smoothly between.
pub struct LegacyHeadFit {
    pub(crate) origin: [f64; 3],
    head: [(f32, f32); 3],
    face: [(f32, f32); 3],
    /// Raw y over which the face frame takes over, toward the front of the face.
    face_front: (f32, f32),
    /// Raw z over which the whole-head frame takes back over, toward the crown.
    crown: (f32, f32),
}

pub(crate) const FNV_HEAD_FIT: LegacyHeadFit = LegacyHeadFit {
    origin: crate::skin_retarget::LEGACY_HEAD_ORIGIN,
    head: LEGACY_HEAD_FRAME,
    face: LEGACY_FACE_FRAME,
    face_front: (0.0, 5.0),
    crown: (9.0, 12.0),
};

/// Children keep their own FNV/FO3 head, placed by the face phase's child fits (mean of male and female, moved to
/// model space as `LEGACY_FACE_FRAME` is), so their hats ride that one frame over the whole head.
pub(crate) const FNV_CHILD_HEAD_FIT: LegacyHeadFit = LegacyHeadFit {
    origin: crate::skin_retarget::LEGACY_HEAD_ORIGIN,
    head: CHILD_FACE_FRAME,
    face: CHILD_FACE_FRAME,
    face_front: (0.0, 5.0),
    crown: (9.0, 12.0),
};
const CHILD_FACE_FRAME: [(f32, f32); 3] = [(0.915, -0.012), (0.916, -0.66), (0.964, 115.37)];

/// Oblivion's raw head space is `Bip01 Head`'s position in model axes. The face phase sets a race's head on FO4's
/// by the fronts of the eyeballs; set there, HeadHuman's crown is 0.9-1.3 under FO4's and its back 0.8-1.1 short, so
/// the skull frame fits HeadHuman onto the envelope of FO4's male and female heads, the crown by a lift alone. The
/// blend bands are FNV's, moved by the difference of the two face frames.
pub(crate) const OBLIVION_HEAD_FIT: LegacyHeadFit = LegacyHeadFit {
    origin: [0.0, -1.187, 112.441],
    head: [(1.014, 0.0), (1.087, -3.63), (1.0, 118.58)],
    face: [(1.0, 0.0), (1.0, -2.84), (1.0, 117.44)],
    face_front: (2.5, 7.5),
    crown: (7.4, 10.4),
};

/// Skyrim's raw head space is its head bone's; the face phase sets a converted face's raw vertices on FO4's head bone.
pub(crate) const SKYRIM_HEAD_PART_FIT: LegacyHeadFit = LegacyHeadFit {
    origin: [0.0, -1.5475, 120.3436],
    head: SKYRIM_FACE_FRAME,
    face: SKYRIM_FACE_FRAME,
    face_front: (0.0, 5.0),
    crown: (9.0, 12.0),
};
const SKYRIM_FACE_FRAME: [(f32, f32); 3] = [(1.0, 0.0), (1.0, -0.8818), (1.0, 120.8437)];

/// Headgear rides the converted face too, 4% larger about the skull's middle: at its own size it lets both Skyrim's faces
/// and FO4's slightly larger heads through.
pub(crate) const SKYRIM_HEADGEAR_FIT: LegacyHeadFit = LegacyHeadFit {
    head: SKYRIM_HEADGEAR_FRAME,
    face: SKYRIM_HEADGEAR_FRAME,
    ..SKYRIM_HEAD_PART_FIT
};
const SKYRIM_HEADGEAR_FRAME: [(f32, f32); 3] = [(1.04, 0.0), (1.04, -0.9418), (1.04, 120.6637)];

/// Hair, beards, brows and scars take the face's own place and other wearables the headgear's, by their head weights.
/// The naked bodies meet FO4's neck where they are, and children keep FO4's own heads.
pub(crate) fn skyrim_head_fit(source_path: &std::path::Path, child: bool) -> Option<&'static LegacyHeadFit> {
    let path = source_path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    let is_in = |folders: &[&str]| folders.iter().any(|folder| path.contains(folder));
    if is_in(&["character assets/hair/", "character assets/beards/", "character assets/faceparts/", "actors/dlc01/character/hair/"]) {
        Some(&SKYRIM_HEAD_PART_FIT)
    } else if child || is_in(&["actors/character/character assets/"]) {
        None
    } else {
        Some(&SKYRIM_HEADGEAR_FIT)
    }
}

/// The fit a converted head-weighted mesh of `source_game` takes, so it meets that game's converted faces.
pub fn legacy_head_fit(source_game: &str, child: bool) -> Option<&'static LegacyHeadFit> {
    match source_game {
        "fnv" | "fo3" if child => Some(&FNV_CHILD_HEAD_FIT),
        "fnv" | "fo3" => Some(&FNV_HEAD_FIT),
        "oblivion" => Some(&OBLIVION_HEAD_FIT),
        _ => None,
    }
}

impl LegacyHeadFit {
    pub fn bake(&self, p: [f32; 3]) -> [f32; 3] {
        let smoothstep = |x: f32, (lo, hi): (f32, f32)| {
            let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };
        let face = smoothstep(p[1], self.face_front) * (1.0 - smoothstep(p[2], self.crown));
        std::array::from_fn(|axis| {
            let frame = |f: [(f32, f32); 3]| p[axis] * f[axis].0 + f[axis].1;
            frame(self.head) * (1.0 - face) + frame(self.face) * face
        })
    }
}

fn is_skinned(nif: &NifFile) -> bool {
    nif.blocks.iter().any(|b| matches!(b.type_name.as_str(), "NiSkinInstance" | "BSDismemberSkinInstance"))
}

pub(crate) fn has_no_skin(nif: &NifFile) -> bool {
    !is_skinned(nif)
        && nif.blocks.iter().any(|b| matches!(b.type_name.as_str(), "NiTriShape" | "NiTriStrips"))
}

/// FO4 only attaches skinned or `Prn`-parented armour, and an FNV/FO3 hat, mask or pair of glasses is neither
/// (those engines hang it by biped slot). Moved into FNV model space and fully weighted to the head, its head share
/// is placed once, by `place_legacy_head_share`; baking to FO4 here as well would float every rigid hat 4 units high.
pub(crate) fn skin_legacy_headgear(nif: &mut NifFile) -> Result<(), String> {
    let shapes: Vec<_> = nif.blocks.iter().filter(|b| matches!(b.type_name.as_str(), "NiTriShape" | "NiTriStrips"))
        .map(|b| (b.block_id, as_skin(nif.world_transform(b.block_id)))).collect();
    let origin = crate::skin_retarget::LEGACY_HEAD_ORIGIN.map(|c| c as f32);
    for (shape, local) in shapes {
        let data = nif.blocks[shape].get_field("Data").and_then(|id| usize::try_from(id.as_i64()).ok()).filter(|id| *id < nif.blocks.len()).ok_or("Rigid wearable has no vertex data")?;
        let Some(NifValue::Array(vertices)) = nif.blocks[data].fields.get_mut("Vertices") else { return Err("Rigid wearable vertices are missing".into()) };
        let to_model = |p: [f32; 3]| -> [f32; 3] { std::array::from_fn(|a| local.transform_point(p)[a] + origin[a]) };
        for vertex in vertices.iter_mut() {
            match vertex {
                NifValue::Vec3(p) => *p = to_model(*p),
                NifValue::Struct(fields) => {
                    let read = |key: &str| match fields.get(key) {
                        Some(NifValue::Float(v)) => *v as f32,
                        _ => 0.0,
                    };
                    let moved = to_model([read("x"), read("y"), read("z")]);
                    for (key, value) in ["x", "y", "z"].into_iter().zip(moved) {
                        fields.insert(key.into(), NifValue::Float(value as f64));
                    }
                }
                _ => return Err("Rigid wearable has an unreadable vertex".into()),
            }
        }
    }
    reset_transforms(nif, usize::MAX);
    skin_rigid_to_bone(nif, "Bip01 Head".into(), crate::skin::source::SkinTransform::identity())
}

fn reset_transforms(nif: &mut NifFile, keep: usize) {
    let NifValue::Struct(identity) = transform_value(crate::skin::source::SkinTransform::identity()) else { unreachable!() };
    for block in nif.blocks.iter_mut().filter(|b| b.block_id != keep && matches!(b.type_name.as_str(), "NiNode" | "NiTriShape" | "NiTriStrips")) {
        for (name, value) in &identity { block.set_field(name, value.clone()); }
    }
}

fn skin_rigid_to_bone(nif: &mut NifFile, parent: String, bone_world: crate::skin::source::SkinTransform) -> Result<(), String> {
    use indexmap::IndexMap;
    let shapes: Vec<_> = nif.blocks.iter().filter(|block| matches!(block.type_name.as_str(), "NiTriShape" | "NiTriStrips"))
        .map(|block| (block.block_id, as_skin(nif.world_transform(block.block_id)))).collect();
    if shapes.is_empty() { return Err("Rigid Oblivion wearable has no geometry".into()); }
    let root = nif.header.footer_roots.first().copied().and_then(|id| usize::try_from(id).ok()).ok_or("Rigid wearable has no root")?;
    let NifValue::Struct(fields) = transform_value(bone_world) else { unreachable!() };
    let bone = nif.add_block("NiNode", Some(fields));
    nif.blocks[bone].set_field("Name", NifValue::String(parent));
    for (shape, local) in shapes {
        let data = nif.blocks[shape].get_field("Data").and_then(|id| usize::try_from(id.as_i64()).ok()).and_then(|id| nif.blocks.get(id)).ok_or("Rigid wearable has no vertex data")?;
        let Some(NifValue::Array(vertices)) = data.get_field("Vertices") else { return Err("Rigid wearable vertices are missing".into()); };
        let weights = (0..vertices.len()).map(|index| NifValue::Struct(IndexMap::from([
            ("Index".into(), NifValue::UInt(index as u64)), ("Weight".into(), NifValue::Float(1.0))
        ]))).collect::<Vec<_>>();
        // NiSkinData maps skeleton to mesh space; the existing converter bakes its inverse.
        let skin_data = nif.add_block("NiSkinData", Some(IndexMap::from([
            ("Skin Transform".into(), transform_value(bone_world.compose(&local).inverse())),
            ("Num Bones".into(), NifValue::UInt(1)), ("Has Vertex Weights".into(), NifValue::Bool(true)),
            ("Bone List".into(), NifValue::Array(vec![NifValue::Struct(IndexMap::from([
                ("Skin Transform".into(), transform_value(local)), ("Num Vertices".into(), NifValue::UInt(weights.len() as u64)),
                ("Vertex Weights".into(), NifValue::Array(weights)),
            ]))])),
        ])));
        let skin = nif.add_block("NiSkinInstance", Some(IndexMap::from([
            ("Data".into(), NifValue::Ref(skin_data as i32)), ("Skin Partition".into(), NifValue::Ref(-1)),
            ("Skeleton Root".into(), NifValue::Ref(root as i32)), ("Num Bones".into(), NifValue::UInt(1)),
            ("Bones".into(), NifValue::Array(vec![NifValue::Ref(bone as i32)])),
        ])));
        nif.blocks[shape].set_field("Skin Instance", NifValue::Ref(skin as i32));
    }
    reset_transforms(nif, bone);
    let mut children = match nif.blocks[root].get_field("Children") { Some(NifValue::Array(children)) => children.clone(), _ => vec![] };
    children.push(NifValue::Ref(bone as i32));
    nif.blocks[root].set_field("Num Children", NifValue::UInt(children.len() as u64));
    nif.blocks[root].set_field("Children", NifValue::Array(children));
    Ok(())
}

/// Oblivion's NiTexturingProperty materials as the FNV/FO3 shader properties the shared conversion reads. Returns the
/// dark-layer bakes the converted shaders name.
pub(crate) fn prepare_oblivion(nif: &mut NifFile, preserve_source_rig: bool, mesh_dir: Option<&str>) -> Result<Vec<crate::convert_file::DarkBake>, String> {
    let mut bakes = Vec::new();
    if !preserve_source_rig && is_shield(nif) && nif
        .blocks
        .iter()
        .any(|block| matches!(block.type_name.as_str(), "NiSkinInstance" | "BSDismemberSkinInstance"))
    {
        return Err("Oblivion shield has an unsupported skinned attachment".into());
    }
    let ids: Vec<_> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "NiTexturingProperty")
        .map(|block| block.block_id)
        .collect();
    for &id in &ids {
        split_by_owner(nif, id);
        promote_lone_dark_layer(&mut nif.blocks[id]);
    }
    let ids: Vec<_> = nif.blocks.iter().filter(|block| block.type_name == "NiTexturingProperty").map(|block| block.block_id).collect();
    for id in ids {
        let shader = &nif.blocks[id];
        let mut vertex_colors = false;
        let mut emissive_vertex_colors = false;
        let mut depth_flags = None;
        let mut wearer_skin = false;
        for owner in &nif.blocks {
            let Some(NifValue::Array(properties)) = owner.get_field("Properties") else { continue };
            if !properties.iter().any(|value| value.as_i64() == id as i64) { continue; }
            depth_flags = Some(inherited_depth_flags(nif, owner.block_id)?);
            let material = properties.iter().filter_map(|value| usize::try_from(value.as_i64()).ok()).filter_map(|id| nif.blocks.get(id))
                .find(|property| property.type_name == "NiMaterialProperty");
            // Oblivion draws a garment's shapes with this material name in the wearer's own skin.
            wearer_skin |= material.is_some_and(|material| matches!(material.get_field("Name"), Some(NifValue::String(name)) if name.trim_end_matches('\0').eq_ignore_ascii_case("skin")))
                && owner.get_field("Skin Instance").is_some_and(|skin| skin.as_i64() >= 0);
            let additive = inherited_property(nif, owner.block_id, "NiAlphaProperty")?.is_some_and(blends_additively);
            for property in properties.iter().filter_map(|value| usize::try_from(value.as_i64()).ok()).filter_map(|id| nif.blocks.get(id)) {
                if property.type_name != "NiVertexColorProperty" { continue; }
                match property.get_field("Vertex Mode") {
                    Some(NifValue::UInt(2) | NifValue::Int(2)) => vertex_colors = true,
                    Some(NifValue::UInt(0) | NifValue::Int(0)) => {},
                    Some(NifValue::String(mode)) if mode == "VERT_MODE_SRC_AMB_DIF" => vertex_colors = true,
                    Some(NifValue::String(mode)) if mode == "VERT_MODE_SRC_IGNORE" => {},
                    Some(NifValue::UInt(1) | NifValue::Int(1)) => {
                        emissive_vertex_colors = emissive_only(property, material, additive)?;
                    }
                    Some(NifValue::String(mode)) if mode == "VERT_MODE_SRC_EMISSIVE" => {
                        emissive_vertex_colors = emissive_only(property, material, additive)?;
                    }
                    value => return Err(format!("Oblivion vertex color mode {value:?} requires a separate material conversion")),
                }
            }
        }
        // Oblivion bump layers on base UVs hold the tangent-space `_n` map, FO4's normal slot. FO4 has
        // one UV transform, so neither layer may carry its own.
        let transformed = |descriptor: &indexmap::IndexMap<String, NifValue>| descriptor.get("Has Texture Transform").is_some_and(|value| value.as_i64() != 0);
        let bump_normal = match (shader.get_field("Bump Map Texture"), shader.get_field("Base Texture")) {
            (Some(NifValue::Struct(bump)), Some(NifValue::Struct(base)))
                if shader.get_field("Has Bump Map Texture").is_some_and(|value| value.as_i64() != 0)
                    && bump.get("UV Set").is_none_or(|value| value.as_i64() == 0)
                    && !transformed(bump)
                    && !transformed(base) =>
            {
                texture_path(nif, bump, mesh_dir).ok().filter(|path| path.to_ascii_lowercase().ends_with("_n.dds"))
            }
            _ => None,
        };
        for layer in [
            "Detail", "Gloss", "Bump Map", "Normal", "Parallax", "Decal 0", "Decal 1", "Decal 2",
            "Decal 3",
        ] {
            if layer == "Bump Map" && bump_normal.is_some() {
                continue;
            }
            if shader
                .get_field(&format!("Has {layer} Texture"))
                .is_some_and(|value| value.as_i64() != 0)
            {
                return Err(format!("Oblivion {layer} texture layer is unsupported"));
            }
        }
        let Some(NifValue::Struct(base)) = shader.get_field("Base Texture") else {
            return Err("Shield has no base texture".into());
        };
        if shader
            .get_field("Num Shader Textures")
            .is_some_and(|value| value.as_i64() != 0)
            || base.get("UV Set").is_some_and(|value| value.as_i64() != 0)
        {
            return Err("Shield requires unsupported shader textures or additional UV sets".into());
        }
        let (uv_offset, uv_scale) = uv_transform(base)?;
        let texture = texture_path(nif, base, mesh_dir)?;
        let normal = bump_normal.unwrap_or_else(|| oblivion_normal_path(&texture));
        // FO4 has no dark map: the base layer is baked with it, which needs both on the same UVs.
        let texture = if shader.get_field("Has Dark Texture").is_some_and(|value| value.as_i64() != 0) {
            let Some(NifValue::Struct(dark)) = shader.get_field("Dark Texture") else {
                return Err("Oblivion dark texture descriptor is missing".into());
            };
            if dark.get("UV Set").is_some_and(|value| value.as_i64() != 0) || transformed(dark) || transformed(base) {
                return Err("Oblivion dark texture needs independent UV mapping".into());
            }
            let dark = texture_path(nif, dark, mesh_dir)?;
            let leaf = |path: &str| path[path.rfind(['/', '\\']).map_or(0, |index| index + 1)..path.len() - 4].to_owned();
            let baked = format!("{}_{}_fo4dark.dds", &texture[..texture.len() - 4], leaf(&dark));
            bakes.push(crate::convert_file::DarkBake { texture: baked.clone(), base: texture, dark });
            baked
        } else { texture };
        let clamp = base.get("Clamp Mode").cloned().unwrap_or(NifValue::UInt(3));
        let glow = if shader.get_field("Has Glow Texture").is_some_and(|value| value.as_i64() != 0) {
            let Some(NifValue::Struct(glow)) = shader.get_field("Glow Texture") else {
                return Err("Oblivion glow texture descriptor is missing".into());
            };
            if glow.get("UV Set").is_some_and(|value| value.as_i64() != 0)
                || glow.get("Has Texture Transform").is_some_and(|value| value.as_i64() != 0)
                || glow.get("Clamp Mode").is_some_and(|value| value.as_i64() != clamp.as_i64())
            {
                return Err("Oblivion glow texture needs independent UV mapping".into());
            }
            texture_path(nif, glow, mesh_dir)?
        } else { String::new() };
        let has_glow = !glow.is_empty();
        let base = base.clone();
        let owner = nif.blocks.iter().find_map(|owner| match owner.get_field("Properties") {
            Some(NifValue::Array(properties)) if properties.iter().any(|value| value.as_i64() == id as i64) => {
                owner.get_field("Name").and_then(|name| match name {
                    NifValue::String(name) => Some(name.trim_end_matches('\0').to_string()),
                    _ => None,
                })
            }
            _ => None,
        });
        if let Some(name) = owner {
            crate::convert_file::adopt_texture_transform_controllers(nif, id, &name, &base);
        }
        let depth_flags = depth_flags.unwrap_or(3);
        let depth_test = u64::from(depth_flags & 1) << 31;
        let depth_write = u64::from((depth_flags >> 1) & 1);
        if emissive_vertex_colors {
            if vertex_colors || has_glow {
                return Err("Oblivion emissive vertex colors cannot share a lit or glow texture material".into());
            }
            let shader = &mut nif.blocks[id];
            shader.type_name = "BSShaderNoLightingProperty".into();
            shader.fields.clear();
            shader.set_field("File Name", NifValue::String(texture));
            // Vertex_Alpha stays: emissive-only fire glows, sunbeams and fountain sheets author partial vertex alpha, so
            // Oblivion draws with it.
            shader.set_field("Shader Flags", NifValue::UInt((1 << 3) | depth_test));
            shader.set_field("Shader Flags 2", NifValue::UInt(depth_write | (1 << 5)));
            shader.set_field("Texture Clamp Mode", clamp);
            shader.set_field("UV Offset", uv_offset);
            shader.set_field("UV Scale", uv_scale);
            continue;
        }
        let set = nif.add_block("BSShaderTextureSet", None);
        nif.blocks[set].set_field("Num Textures", NifValue::UInt(6));
        nif.blocks[set].set_field(
            "Textures",
            NifValue::Array(
                [
                    texture,
                    normal,
                    glow,
                    String::new(),
                    String::new(),
                    String::new(),
                ]
                .into_iter()
                .map(NifValue::String)
                .collect(),
            ),
        );
        let shader = &mut nif.blocks[id];
        shader.type_name = "BSShaderPPLightingProperty".into();
        shader.fields.clear();
        shader.set_field("Name", NifValue::String(String::new()));
        shader.set_field("Texture Set", NifValue::Ref(set as i32));
        shader.set_field("Shader Flags", NifValue::UInt(1 | depth_test));
        shader.set_field("Shader Flags 2", NifValue::UInt(depth_write | if vertex_colors { 1 << 5 } else { 0 }));
        if wearer_skin {
            shader.set_field("Shader Type", NifValue::String("SHADER_SKIN".into()));
        } else if has_glow {
            shader.set_field("Shader Type", NifValue::String("Glow Shader".into()));
        }
        shader.set_field("Texture Clamp Mode", clamp);
        shader.set_field("UV Offset", uv_offset);
        shader.set_field("UV Scale", uv_scale);
    }
    let depth_properties = nif.blocks.iter().filter(|block| block.type_name == "NiZBufferProperty").map(|block| block.block_id).collect::<Vec<_>>();
    nif.remove_blocks(&depth_properties);
    Ok(bakes)
}

/// A dark map multiplies the colour below it; with no base map that is the lit or vertex colour, as a
/// base map would, so it takes the base slot.
fn promote_lone_dark_layer(texturing: &mut crate::model::NifBlock) {
    let has_dark = texturing.get_field("Has Dark Texture").is_some_and(|value| value.as_i64() != 0);
    if texturing.get_field("Base Texture").is_some() || !has_dark {
        return;
    }
    let Some(dark) = texturing.fields.shift_remove("Dark Texture") else { return };
    texturing.set_field("Base Texture", dark);
    texturing.set_field("Has Base Texture", NifValue::Bool(true));
    texturing.set_field("Has Dark Texture", NifValue::Bool(false));
}

/// The texturing property becomes a shape's FO4 shader, and FO4 hangs while drawing shapes that share one shader block. Each
/// owner also has its own depth state and vertex colours in it.
fn split_by_owner(nif: &mut NifFile, id: usize) {
    let is_owner = |block: &&crate::model::NifBlock| {
        matches!(block.get_field("Properties"), Some(NifValue::Array(properties)) if properties.iter().any(|value| value.as_i64() == id as i64))
    };
    let owners = nif.blocks.iter().filter(is_owner).map(|block| block.block_id).collect::<Vec<_>>();
    for owner in owners.into_iter().skip(1) {
        let copy = nif.add_block("NiTexturingProperty", Some(nif.blocks[id].fields.clone()));
        if let Some(NifValue::Array(properties)) = nif.blocks[owner].fields.get_mut("Properties") {
            for property in properties.iter_mut().filter(|value| value.as_i64() == id as i64) {
                *property = NifValue::Ref(copy as i32);
            }
        }
    }
}

fn inherited_depth_flags(nif: &NifFile, owner: usize) -> Result<u8, String> {
    let Some(property) = inherited_property(nif, owner, "NiZBufferProperty")? else { return Ok(3) };
    match property.get_field("Function") {
        Some(NifValue::UInt(3) | NifValue::Int(3)) => {},
        Some(NifValue::String(function)) if function == "TEST_LESS_EQUAL" => {},
        _ => return Err("Oblivion depth comparison requires a separate material conversion".into()),
    }
    Ok(property.get_field("Flags").map_or(3, NifValue::as_i64) as u8 & 3)
}

/// The nearest property of `type_name` on `owner` or its ancestors: Gamebryo properties inherit down the scene graph.
fn inherited_property<'a>(nif: &'a NifFile, mut owner: usize, type_name: &str) -> Result<Option<&'a crate::model::NifBlock>, String> {
    for _ in 0..nif.blocks.len() {
        if let Some(NifValue::Array(properties)) = nif.blocks[owner].get_field("Properties")
            && let Some(property) = properties.iter().filter_map(|value| usize::try_from(value.as_i64()).ok()).filter_map(|id| nif.blocks.get(id)).find(|property| property.type_name == type_name)
        {
            return Ok(Some(property));
        }
        let Some(parent) = nif.blocks.iter().find(|block| matches!(block.get_field("Children"), Some(NifValue::Array(children)) if children.iter().any(|child| child.as_i64() == owner as i64))) else { return Ok(None) };
        owner = parent.block_id;
    }
    Err("Oblivion material ancestry contains a cycle".into())
}

/// NiAlphaProperty with blending on (flag bit 0) and destination factor ONE (bits 5-8 = 0): the surface only adds light.
fn blends_additively(alpha: &crate::model::NifBlock) -> bool {
    alpha.get_field("Flags").is_some_and(|flags| flags.as_i64() & 1 != 0 && (flags.as_i64() >> 5) & 0xF == 0)
}

/// A static TexDesc transform as FO4's `uv * UV Scale + UV Offset`. Gamebryo's Max method computes
/// `C + R * S * (uv + T - C)` (NifSkope's renderer); only R = +-I folds into a scale.
pub(crate) fn uv_transform(descriptor: &indexmap::IndexMap<String, NifValue>) -> Result<(NifValue, NifValue), String> {
    use crate::model::value_f64;
    let uv = |[u, v]: [f64; 2]| NifValue::Struct(indexmap::IndexMap::from([("u".into(), NifValue::Float(u)), ("v".into(), NifValue::Float(v))]));
    if !descriptor.get("Has Texture Transform").is_some_and(|value| value.as_i64() != 0) {
        return Ok((uv([0.0; 2]), uv([1.0; 2])));
    }
    if !matches!(descriptor.get("Transform Method"), None | Some(NifValue::UInt(1) | NifValue::Int(1))) {
        return Err("Oblivion texture transform method is unsupported".into());
    }
    let pair = |name: &str, default: f64| match descriptor.get(name) {
        Some(NifValue::Struct(fields)) => [fields.get("u"), fields.get("v")].map(|value| value_f64(value).unwrap_or(default)),
        _ => [default; 2],
    };
    let (translation, center) = (pair("Translation", 0.0), pair("Center", 0.0));
    let rotation = value_f64(descriptor.get("Rotation")).unwrap_or(0.0).abs();
    let flip = if rotation < 1e-4 {
        1.0
    } else if (rotation - std::f64::consts::PI).abs() < 1e-4 {
        -1.0
    } else {
        return Err("Oblivion texture transform rotation is unsupported".into());
    };
    let scale = pair("Scale", 1.0).map(|value| flip * value);
    let offset = std::array::from_fn(|axis| center[axis] + scale[axis] * (translation[axis] - center[axis]));
    Ok((uv(offset), uv(scale)))
}

fn emissive_only(property: &crate::model::NifBlock, material: Option<&crate::model::NifBlock>, additive: bool) -> Result<bool, String> {
    let black = |name: &str| match material.and_then(|material| material.get_field(name)) {
        Some(NifValue::Struct(color)) => ["r", "g", "b"].iter().all(|channel| crate::model::value_f64(color.get(*channel)) == Some(0.0)),
        Some(NifValue::Color3(color)) => color.iter().all(|channel| *channel == 0.0),
        _ => false,
    };
    match property.get_field("Lighting Mode") {
        Some(NifValue::UInt(0) | NifValue::Int(0)) => Ok(true),
        Some(NifValue::String(mode)) if mode == "LIGHT_MODE_EMISSIVE" => Ok(true),
        // Ambient and diffuse terms scale black material colours to zero, leaving the emissive term.
        _ if black("Ambient Color") && black("Diffuse Color") => Ok(true),
        // Gamebryo adds the vertex colour (emissive) to the material's lit ambient/diffuse term. FO4 has no shader with
        // both: a lit shader's emit is one uniform colour and its vertex colours tint albedo. An additive surface only
        // adds light, so it keeps the per-vertex term on the unlit effect shader; the scene-lit share is not carried.
        _ if additive => Ok(true),
        _ => Err("Oblivion emissive vertex colors with ambient/diffuse lighting require a separate material conversion".into()),
    }
}

fn oblivion_normal_path(texture: &str) -> String {
    let leaf = texture.rfind(['/', '\\']).map_or(0, |index| index + 1);
    let stem = &texture[leaf..texture.len() - 4];
    format!("{}{}_n.dds", &texture[..leaf], stem.split('_').next().unwrap())
}

#[cfg(test)]
mod tests {

    #[test]
    fn oblivion_texture_names_resolve_to_the_dds_beside_the_mesh() {
        use crate::model::{NifFile, NifValue};
        let mut nif = NifFile::new("oblivion");
        let path = |nif: &mut NifFile, name: &str, mesh_dir: Option<&str>| {
            let source = nif.add_block("NiSourceTexture", Some(indexmap::IndexMap::from([("File Name".to_owned(), NifValue::String(name.into()))])));
            super::texture_path(nif, &indexmap::IndexMap::from([("Source".to_owned(), NifValue::Int(source as i64))]), mesh_dir)
        };
        let dir = super::oblivion_mesh_dir(std::path::Path::new("D:/x/extracted/oblivionremastered/meshes/weapons/gromite/gromitearrow.nif"));
        assert_eq!(dir.as_deref(), Some("weapons\\gromite"));
        assert_eq!(path(&mut nif, "GromiteQuiver.nif", dir.as_deref()).unwrap(), "textures\\weapons\\gromite\\GromiteQuiver.dds");
        assert_eq!(path(&mut nif, "Grey.dds", Some("characters\\hair")).unwrap(), "textures\\characters\\hair\\Grey.dds");
        assert_eq!(path(&mut nif, "Textures\\Clutter\\Candle.DDS", dir.as_deref()).unwrap(), "Textures\\Clutter\\Candle.DDS");
        assert_eq!(path(&mut nif, "textures\\clutter\\sign.tga", None).unwrap(), "textures\\clutter\\sign.dds");
        assert_eq!(path(&mut nif, "Bare.dds", None).unwrap(), "Bare.dds", "no mesh folder known: left as it was");
        assert!(path(&mut nif, "textures\\no.extension\\file", None).is_err());
        assert_eq!(super::oblivion_mesh_dir(std::path::Path::new("meshes/marker_divine.nif")), None);
    }
}

/// Oblivion's DX9 loader asks for the `.dds` of any texture name, and a bare name is found in the mesh's own
/// folder under `textures\` (the hair meshes' `grey.dds`).
fn texture_path(nif: &NifFile, descriptor: &indexmap::IndexMap<String, NifValue>, mesh_dir: Option<&str>) -> Result<String, String> {
    let source = descriptor.get("Source")
        .and_then(|value| usize::try_from(value.as_i64()).ok())
        .and_then(|id| nif.blocks.get(id))
        .ok_or("Oblivion texture reference is invalid")?;
    let path = match source.get_field("File Name") {
        Some(NifValue::String(path)) => Some(path),
        Some(NifValue::Struct(fields)) => match fields.get("String") {
            Some(NifValue::String(path)) => Some(path),
            _ => None,
        },
        _ => None,
    }.ok_or("Oblivion texture path is not a DDS file")?;
    let leaf_at = path.rfind(['/', '\\']).map_or(0, |index| index + 1);
    let stem_end = path.rfind('.').filter(|&dot| dot > leaf_at).ok_or("Oblivion texture path is not a DDS file")?;
    let path = if path.to_ascii_lowercase().ends_with(".dds") { path.clone() } else { format!("{}.dds", &path[..stem_end]) };
    Ok(match mesh_dir {
        Some(dir) if leaf_at == 0 => format!("textures\\{dir}\\{path}"),
        _ => path,
    })
}

pub(crate) fn oblivion_mesh_dir(src: &std::path::Path) -> Option<String> {
    let parts: Vec<String> = src.parent()?.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect();
    let meshes = parts.iter().rposition(|part| part.eq_ignore_ascii_case("meshes"))?;
    (meshes + 1 < parts.len()).then(|| parts[meshes + 1..].join("\\"))
}

/// A Skyrim shield's basis on LArm_Hand in one perspective: its turn on WeaponLeft, under WeaponLeft's bind.
pub fn skyrim_basis(first_person: bool) -> ([f32; 4], [f32; 3]) {
    let (rotation, translation) = WEAPON_LEFT_BIND;
    (crate::skyrim_collision::quaternion_product(rotation, SKYRIM_ROTATIONS[first_person as usize]), translation)
}

/// The shield's `Prn` marker, the basis node [`align`] adds, the FO4 bone it hangs on and the basis.
fn shield_seat(nif: &NifFile) -> Option<(usize, &'static str, &'static str, ([f32; 4], [f32; 3]))> {
    let (marker, parent) = attachment(nif)?;
    if parent.eq_ignore_ascii_case("SHIELD") {
        Some((marker, "B21_TES_SkyrimShield", "LArm_Hand", skyrim_basis(false)))
    } else if parent == "Bip01 L ForearmTwist" {
        Some((marker, "B21_TES_OblivionShield", "LArm_ForeArm2", (OBLIVION_ROTATION, [0.0; 3])))
    } else {
        None
    }
}

/// The basis (turn, offset) [`align`] will place this shield's parts by: a Skyrim shield's root collision body takes
/// the same placement before it converts.
pub(crate) fn shield_basis(nif: &NifFile) -> Option<([f32; 4], [f32; 3])> {
    shield_seat(nif).map(|(.., basis)| basis)
}

pub(crate) fn align(nif: &mut NifFile) -> bool {
    let Some((marker, name, bone, (rotation, translation))) = shield_seat(nif) else {
        return false;
    };
    // Oblivion's collision converts fixed, so it never takes the proxy and can turn with the parts.
    if !insert_root_basis(nif, name, rotation, translation, name == "B21_TES_OblivionShield") {
        return false;
    }
    nif.blocks[marker].set_field("String Data", NifValue::String(bone.into()));
    nif.rebuild_header();
    true
}

/// Moves the root's children (and its collision when `move_collision`) under a new child node `name` turned by
/// `rotation` and offset by `translation`. A dynamic body must stay on the root (on a child node FO4 crashes once
/// the model hangs on an actor), so such a body takes the turn before it converts
/// ([`crate::skyrim_collision::seat_body_on_root`]).
pub(crate) fn insert_root_basis(nif: &mut NifFile, name: &str, rotation: [f32; 4], translation: [f32; 3], move_collision: bool) -> bool {
    let Some(root) = nif
        .header
        .footer_roots
        .first()
        .and_then(|id| usize::try_from(*id).ok())
        .filter(|id| *id < nif.blocks.len())
    else {
        return false;
    };
    let children = nif.blocks[root]
        .get_field("Children")
        .cloned()
        .unwrap_or(NifValue::Array(vec![]));
    let count = match &children {
        NifValue::Array(children) => children.len(),
        _ => 0,
    };
    let basis = nif.add_block("NiNode", None);
    nif.blocks[basis].set_field("Name", NifValue::String(name.into()));
    nif.blocks[basis].set_field("Flags", NifValue::UInt(14));
    nif.blocks[basis].set_field(
        "Rotation",
        NifValue::Matrix33(crate::skyrim_weapon::quat_matrix(rotation)),
    );
    nif.blocks[basis].set_field("Translation", NifValue::Vec3(translation));
    nif.blocks[basis].set_field("Scale", NifValue::Float(1.0));
    nif.blocks[basis].set_field("Controller", NifValue::Ref(-1));
    nif.blocks[basis].set_field("Children", children);
    nif.blocks[basis].set_field("Num Children", NifValue::UInt(count as u64));
    nif.blocks[basis].set_field("Collision Object", NifValue::Ref(-1));
    nif.blocks[root].set_field("Children", NifValue::Array(vec![NifValue::Ref(basis as i32)]));
    nif.blocks[root].set_field("Num Children", NifValue::UInt(1));
    if move_collision && let Some(collision) = nif.blocks[root].get_field("Collision Object").and_then(|value| usize::try_from(value.as_i64()).ok()) {
        nif.blocks[basis].set_field("Collision Object", NifValue::Ref(collision as i32));
        nif.blocks[root].set_field("Collision Object", NifValue::Ref(-1));
        if let Some(collision) = nif.blocks.get_mut(collision) {
            collision.set_field("Target", NifValue::Ref(basis as i32));
        }
    }
    true
}

/// (source `Prn` bone, FO4 bone, turn, offset)
pub type HeldObjectBone = (&'static str, &'static str, [f32; 4], [f32; 3]);

/// The FO4 bone an FO3/FNV anim object's `Prn` bone lands on, and the source bone in that bone's frame while the
/// retargeted human idles play: the turn is the same in every clip. The hands hold, so their objects take no
/// offset; the rest anchor what stands on a table or the floor, which the offset puts back (a head's is the face
/// fit's).
pub const HELD_OBJECT_BONES: [HeldObjectBone; 8] = [
    ("Bip01 R Hand", "RArm_Hand", [-0.9995, 0.0033, -0.0306, 0.0089], [0.0; 3]),
    ("Bip01 L Hand", "LArm_Hand", [0.9995, -0.0034, -0.0306, 0.0089], [0.0; 3]),
    ("Bip01", "Root", [0.0, 0.0, 0.0, 1.0], [0.0; 3]),
    ("Bip01 Pelvis", "Pelvis", [0.0, 0.0, 0.0, 1.0], [-1.2, 0.5, 0.0]),
    ("Bip01 Head", "Head", [0.0, 0.0, -0.0311, 0.9995], [-4.8, 0.0, 0.0]),
    // shortcut: the dealer's, who stands; the seated gambler's chips land up to 6 units off.
    ("Bip01 L Foot", "LLeg_Foot", [0.0602, -0.0329, -0.4659, 0.8822], [0.1, 2.2, 7.3]),
    ("Bip01 L Toe0", "LLeg_Toe1", [0.0, -0.0671, 0.0, 0.9977], [4.7, 1.8, 8.9]),
    ("Bip01 R Toe0", "RLeg_Toe1", [0.0003, 0.0764, 0.0113, 0.997], [4.0, 1.1, -8.8]),
];
const UNTURNED: [f32; 4] = [0.0, 0.0, 0.0, 1.0];
/// Oblivion's, and Skyrim's. A converted clip that holds something keys FO4's AnimObject bones where the source's
/// were (`OBLIVION_HELD`, `SKYRIM_HELD`), so what hangs on those takes no turn. The chest carries what the hands
/// play, so it takes the offset too. Skyrim's forearms are left out: no converted idle wears arm cuffs.
pub const OBLIVION_HELD_OBJECT_BONES: [HeldObjectBone; 4] = [
    ("Weapon", "AnimObjectR1", UNTURNED, [0.0; 3]),
    ("Torch", "AnimObjectL1", UNTURNED, [0.0; 3]),
    ("Bip01 Spine", "Spine1", [0.0, 0.0, 0.0023, 1.0], [1.7, -0.7, 0.1]),
    ("Bip01 Spine2", "Chest", [0.0, 0.0, -0.0316, 0.9995], [0.9, 0.0, 0.0]),
];
pub const SKYRIM_HELD_OBJECT_BONES: [HeldObjectBone; 9] = [
    ("AnimObjectR", "AnimObjectR1", UNTURNED, [0.0; 3]),
    ("AnimObjectL", "AnimObjectL1", UNTURNED, [0.0; 3]),
    ("NPC R MagicNode [RMag]", "AnimObjectR2", UNTURNED, [0.0; 3]),
    ("NPC L MagicNode [LMag]", "AnimObjectL2", UNTURNED, [0.0; 3]),
    ("AnimObjectA", "AnimObjectA", UNTURNED, [0.0; 3]),
    ("AnimObjectB", "AnimObjectB", UNTURNED, [0.0; 3]),
    ("NPC R Hand [RHnd]", "RArm_Hand", [-0.0806, 0.7086, -0.0111, 0.7009], [0.0; 3]),
    ("NPC L Hand [LHnd]", "LArm_Hand", [0.0112, 0.7009, 0.0805, 0.7086], [0.0; 3]),
    ("NPC Spine2 [Spn2]", "Chest", [-0.0594, 0.7046, 0.0594, 0.7046], [0.4, -6.4, -0.4]),
];

pub fn held_object_bones(source_game: &str) -> &'static [HeldObjectBone] {
    match source_game {
        "fnv" | "fo3" => &HELD_OBJECT_BONES,
        "oblivion" => &OBLIVION_HELD_OBJECT_BONES,
        "skyrimse" => &SKYRIM_HELD_OBJECT_BONES,
        _ => &[],
    }
}

/// Hangs an anim object on FO4's skeleton. Other models hang on the same bones, so the source folder tells, except
/// that nothing else hangs on an FO3/FNV hand or a Skyrim anim object bone. Oblivion, Skyrim and FO3's `Bip01` drop
/// the root's own transform. Its collision goes: nothing in a hand collides in FO4.
pub(crate) fn hang_held_object(nif: &mut NifFile, src: &std::path::Path, source_game: &str) -> bool {
    let Some((marker, parent)) = attachment(nif) else { return false };
    let Some(&(source, bone, rotation, translation)) = held_object_bones(source_game).iter().find(|row| row.0 == parent) else { return false };
    let in_folder = src.parent().is_some_and(|folder| folder.components().any(|part| {
        let part = part.as_os_str().to_string_lossy().to_ascii_lowercase();
        part.starts_with("animobject") || part == "idleobjects"
    }));
    if !in_folder && source.starts_with("AnimObject") {
        // Hearthfire's doll is an item too, which needs its body.
        nif.blocks[marker].set_field("String Data", NifValue::String(bone.into()));
        return true;
    }
    let tes = matches!(source_game, "oblivion" | "skyrimse");
    if !in_folder && (tes || !source.ends_with(" Hand")) || is_skinned(nif) {
        return false;
    }
    let Some(root) = nif.header.footer_roots.first().and_then(|id| usize::try_from(*id).ok()).filter(|id| *id < nif.blocks.len()) else { return false };
    if tes || source == "Bip01" {
        let NifValue::Struct(identity) = transform_value(crate::skin::source::SkinTransform::identity()) else { unreachable!() };
        for (name, value) in identity {
            nif.blocks[root].set_field(&name, value);
        }
    } else {
        bake_rigid_attachment_root(nif);
    }
    if rotation != UNTURNED || translation != [0.0; 3] {
        insert_root_basis(nif, "B21_HeldObjectBasis", rotation, translation, false);
    }
    nif.blocks[marker].set_field("String Data", NifValue::String(bone.into()));
    while let Some(node) = nif.blocks.iter().find(|block| block.get_field("Collision Object").is_some_and(|id| id.as_i64() >= 0)).map(|block| block.block_id) {
        if !crate::operations::collision::remove_collision(nif, node).success {
            break;
        }
    }
    nif.rebuild_header();
    true
}

/// Gamebryo hangs a `Prn` part under its bone with the part root's own transform; FO4 attaches the root at the
/// bone itself, so a part whose root is turned sits sideways. The root's transform moves onto a child that holds
/// the old children, which places the part the same under either rule.
pub(crate) fn bake_rigid_attachment_root(nif: &mut NifFile) -> bool {
    if attachment(nif).is_none() || !has_no_skin(nif) {
        return false;
    }
    let Some(root) = nif.header.footer_roots.first().and_then(|id| usize::try_from(*id).ok()).filter(|id| *id < nif.blocks.len()) else {
        return false;
    };
    let animated = nif.blocks[root].get_field("Controller").is_some_and(|controller| controller.as_i64() >= 0);
    let transform = nif.world_transform(root);
    let identity = crate::operations::nif_file_ext::Transform::IDENTITY;
    let close = |a: f64, b: f64| (a - b).abs() < 1e-5;
    let is_identity = close(transform.scale, 1.0)
        && (0..3).all(|i| close(transform.translation[i], 0.0) && (0..3).all(|j| close(transform.rotation[i][j], identity.rotation[i][j])));
    if animated || is_identity {
        return false;
    }
    let children = nif.blocks[root].get_field("Children").cloned().unwrap_or(NifValue::Array(vec![]));
    let count = match &children { NifValue::Array(children) => children.len(), _ => 0 };
    let basis = nif.add_block("NiNode", None);
    for field in ["Translation", "Rotation", "Scale"] {
        if let Some(value) = nif.blocks[root].get_field(field).cloned() {
            nif.blocks[basis].set_field(field, value);
        }
    }
    nif.blocks[basis].set_field("Name", NifValue::String("B21_PrnRootBasis".into()));
    nif.blocks[basis].set_field("Flags", NifValue::UInt(14));
    nif.blocks[basis].set_field("Controller", NifValue::Ref(-1));
    nif.blocks[basis].set_field("Collision Object", NifValue::Ref(-1));
    nif.blocks[basis].set_field("Children", children);
    nif.blocks[basis].set_field("Num Children", NifValue::UInt(count as u64));
    let NifValue::Struct(identity) = transform_value(crate::skin::source::SkinTransform::identity()) else { unreachable!() };
    for (name, value) in identity {
        nif.blocks[root].set_field(&name, value);
    }
    nif.blocks[root].set_field("Children", NifValue::Array(vec![NifValue::Ref(basis as i32)]));
    nif.blocks[root].set_field("Num Children", NifValue::UInt(1));
    nif.rebuild_header();
    true
}

pub fn first_person(nif: &NifFile) -> Option<NifFile> {
    let (id, rotation) = nif.blocks.iter().find_map(|block| match block.get_field("Name") {
        Some(NifValue::String(name)) if name == "B21_TES_SkyrimShield" => Some((block.block_id, skyrim_basis(true).0)),
        Some(NifValue::String(name)) if name == "B21_TES_OblivionShield" => Some((block.block_id, OBLIVION_ROTATION)),
        _ => None,
    })?;
    let mut output = nif.clone();
    output.blocks[id].set_field(
        "Rotation",
        NifValue::Matrix33(crate::skyrim_weapon::quat_matrix(rotation)),
    );
    Some(output)
}

#[cfg(test)]
mod attachment_tests {
    use super::*;

    #[test]
    fn skyrim_shield_on_the_hand_sits_where_it_sat_on_weapon_left() {
        use crate::operations::nif_file_ext::Transform;
        let node = |rotation: [f32; 4], translation: [f32; 3]| {
            let mut nif = NifFile::new("fo4");
            let id = nif.add_block("NiNode", None);
            nif.blocks[id].set_field("Rotation", NifValue::Matrix33(crate::skyrim_weapon::quat_matrix(rotation)));
            nif.blocks[id].set_field("Translation", NifValue::Vec3(translation));
            nif.blocks[id].set_field("Scale", NifValue::Float(1.0));
            Transform::from_block(&nif.blocks[id])
        };
        let weapon_left = node(WEAPON_LEFT_BIND.0, WEAPON_LEFT_BIND.1);
        for first in [false, true] {
            let (rotation, translation) = skyrim_basis(first);
            let expected = weapon_left.compose(&node(SKYRIM_ROTATIONS[first as usize], [0.0; 3]));
            let actual = node(rotation, translation);
            for i in 0..3 {
                assert!((expected.translation[i] - actual.translation[i]).abs() < 1.0e-4, "first={first}");
                for j in 0..3 {
                    assert!((expected.rotation[i][j] - actual.rotation[i][j]).abs() < 1.0e-4, "first={first}: {expected:?} vs {actual:?}");
                }
            }
        }
    }

    #[test]
    fn prn_part_root_transform_moves_onto_a_child_basis() {
        let mut nif = NifFile::new("fnv");
        let root = nif.add_block("NiNode", None);
        nif.header.footer_roots = vec![root as i32];
        let rotation = [[0.0, 0.0, -1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]];
        nif.blocks[root].set_field("Rotation", NifValue::Matrix33(rotation));
        nif.blocks[root].set_field("Translation", NifValue::Vec3([0.0, 0.0, 0.0]));
        let marker = nif.add_block("NiStringExtraData", None);
        nif.blocks[marker].set_field("Name", NifValue::String("Prn".into()));
        nif.blocks[marker].set_field("String Data", NifValue::String("Bip01 Head".into()));
        nif.blocks[root].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(marker as i32)]));
        let shape = nif.add_block("NiTriStrips", None);
        nif.blocks[shape].set_field("Translation", NifValue::Vec3([1.0, 2.0, 3.0]));
        nif.blocks[root].set_field("Children", NifValue::Array(vec![NifValue::Ref(shape as i32)]));
        let before = nif.world_transform(shape);

        assert!(bake_rigid_attachment_root(&mut nif));
        assert_eq!(nif.world_transform(root).rotation, crate::operations::nif_file_ext::Transform::IDENTITY.rotation);
        let after = nif.world_transform(shape);
        for i in 0..3 {
            assert!((after.translation[i] - before.translation[i]).abs() < 1e-6);
            for j in 0..3 {
                assert!((after.rotation[i][j] - before.rotation[i][j]).abs() < 1e-6);
            }
        }
        assert!(!bake_rigid_attachment_root(&mut nif), "an identity root is left alone");
    }

    #[test]
    fn fo3_anim_objects_hang_on_fo4_bones() {
        let object = |parent: &str| {
            let mut nif = NifFile::new("fo3");
            let root = nif.add_block("NiNode", None);
            nif.header.footer_roots = vec![root as i32];
            if parent == "Bip01" {
                nif.blocks[root].set_field("Rotation", NifValue::Matrix33([[0.0, 0.0, -1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]]));
            }
            let marker = nif.add_block("NiStringExtraData", None);
            nif.blocks[marker].set_field("Name", NifValue::String("Prn".into()));
            nif.blocks[marker].set_field("String Data", NifValue::String(parent.into()));
            nif.blocks[root].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(marker as i32)]));
            let shape = nif.add_block("NiTriStrips", None);
            nif.blocks[shape].set_field("Translation", NifValue::Vec3([11.0, 7.0, 1.0]));
            nif.blocks[root].set_field("Children", NifValue::Array(vec![NifValue::Ref(shape as i32)]));
            (nif, marker, shape)
        };
        let hung_in = |game: &str, parent: &str, folder: &str| {
            let (mut nif, marker, shape) = object(parent);
            hang_held_object(&mut nif, &std::path::Path::new("meshes").join(folder).join("a.nif"), game).then(|| (nif.blocks[marker].get_field("String Data").cloned(), nif.world_transform(shape).translation))
        };
        let hung = |parent: &str, folder: &str| hung_in("fnv", parent, folder);
        let near = |at: [f64; 3], expected: [f64; 3]| assert!((0..3).all(|i| (at[i] - expected[i]).abs() < 1.0), "{at:?}");
        let (bone, at) = hung("Bip01 R Hand", "AnimObjects").unwrap();
        assert_eq!(bone, Some(NifValue::String("RArm_Hand".into())));
        near(at, [11.0, -7.0, -1.0]);
        let (bone, at) = hung("Bip01", "AnimObjects").unwrap();
        assert_eq!(bone, Some(NifValue::String("Root".into())));
        near(at, [11.0, 7.0, 1.0]);
        assert!(hung("Bip01 Head", "DLCAnch/AnimObjects").is_some() && hung("Bip01 Head", "armor/headgear").is_none());
        assert!(hung("Bip01 Spine", "AnimObjects").is_none());

        for (game, source, folder, expected) in [
            ("oblivion", "Weapon", "idleobjects", "AnimObjectR1"),
            ("skyrimse", "AnimObjectL", "animobjects/dlc02", "AnimObjectL1"),
            ("skyrimse", "AnimObjectR", "_byoh/clutter/doll", "AnimObjectR1"),
        ] {
            let (bone, at) = hung_in(game, source, folder).unwrap();
            assert_eq!(bone, Some(NifValue::String(expected.into())));
            near(at, [11.0, 7.0, 1.0]);
        }
        assert!(hung_in("oblivion", "Torch", "lights").is_none() && hung_in("skyrimse", "NPC R Hand [RHnd]", "armor").is_none());
    }

    /// A bone turned the way Oblivion's head and finger bones are, as the skeleton stores it on disk (`m13` 1, `m31`
    /// -1: bone x up, bone z to -x). A ring sits in its finger bone's axes, so its offset turns with the bone; head
    /// gear is in raw FaceGen head space, so it only moves to the bone.
    #[test]
    fn rigid_wearable_skin_preserves_attachment_basis_and_local_offset() {
        let skinned = |parent: &str| {
            let mut skeleton = NifFile::new("oblivion");
            let bone = skeleton.add_block("NiNode", None);
            skeleton.blocks[bone].set_field("Name", NifValue::String(parent.into()));
            skeleton.blocks[bone].set_field("Translation", NifValue::Vec3([0.0, 0.0, 10.0]));
            let on_disk = [("m11", 0.0), ("m12", 0.0), ("m13", 1.0), ("m21", 0.0), ("m22", 1.0), ("m23", 0.0), ("m31", -1.0), ("m32", 0.0), ("m33", 0.0)];
            skeleton.blocks[bone].set_field("Rotation", NifValue::Struct(on_disk.into_iter().map(|(key, value)| (key.to_string(), NifValue::Float(value))).collect()));
            let mut nif = NifFile::new("oblivion");
            let root = nif.add_block("NiNode", None);
            nif.header.footer_roots = vec![root as i32];
            let marker = nif.add_block("NiStringExtraData", None);
            nif.blocks[marker].set_field("Name", NifValue::String("Prn".into()));
            nif.blocks[marker].set_field("String Data", NifValue::String(parent.into()));
            let shape = nif.add_block("NiTriShape", None);
            nif.blocks[shape].set_field("Name", NifValue::String("Wearable".into()));
            nif.blocks[shape].set_field("Translation", NifValue::Vec3([1.0, 0.0, 0.0]));
            let data = nif.add_block("NiTriShapeData", None);
            nif.blocks[data].set_field("Vertices", NifValue::Array(vec![NifValue::Vec3([0.0; 3]); 3]));
            nif.blocks[data].set_field("Num Vertices", NifValue::UInt(3));
            nif.blocks[shape].set_field("Data", NifValue::Ref(data as i32));
            nif.blocks[root].set_field("Children", NifValue::Array(vec![NifValue::Ref(shape as i32)]));
            skin_oblivion_attachment(&mut nif, &skeleton).unwrap();
            assert!(attachment(&nif).is_none());
            let shape = nif.blocks.iter().find(|b| b.type_name == "NiTriShape").unwrap();
            let skin = crate::skin::source::parse_skin_chain(&nif, shape.block_id).unwrap().unwrap();
            assert!(skin.data_influences.iter().all(|weights| weights.slots == vec![(0, 1.0)]));
            assert_eq!(shape.get_field("Translation"), Some(&NifValue::Vec3([0.0; 3])));
            let model = skin.skin_transform.inverse();
            [[0.0; 3], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]].map(|p| model.transform_point(p))
        };
        assert_eq!(skinned("Bip01 R Finger1"), [[0.0, 0.0, 11.0], [0.0, 0.0, 12.0], [-1.0, 0.0, 11.0]]);
        assert_eq!(skinned("Bip01 Head"), [[1.0, 0.0, 10.0], [2.0, 0.0, 10.0], [1.0, 0.0, 11.0]]);
    }

    /// Real worst cases: FO4 head vertices that poked through FNV `cowboyhat2.nif` under the face-only frame, with the
    /// source triangle each ray pierces. Head vertices are in the FO4 head-bone frame; the hat is raw FNV head space.
    #[test]
    fn baked_cowboy_hat_covers_the_fo4_heads_of_both_sexes() {
        const CENTRE: [f32; 3] = [0.0, 1.0, 0.0];
        // CowboyHat2.nif's BSSkin bone transform: FO4 model space to head-bone frame.
        const MODEL_TO_HEAD: [f32; 3] = [0.0, 0.8818, -120.8437];
        let cases: [([f32; 3], [[f32; 3]; 3]); 6] = [
            ([0.0, -0.069, 11.344], [[0.0734, -0.0908, 15.2653], [-1.0638, -5.7115, 15.3929], [0.1111, -6.0311, 15.3929]]),
            ([-1.688, -6.547, 4.922], [[-1.962, -6.3428, 11.5026], [-2.49, -6.0548, 8.5689], [-0.055, -6.6072, 8.4413]]),
            ([-3.123, -5.828, 5.074], [[-2.49, -6.0548, 8.5689], [-1.962, -6.3428, 11.5026], [-4.2946, -4.6935, 11.6939]]),
            ([0.0, 1.713, 11.195], [[0.0734, -0.0908, 15.2653], [0.1072, 5.6285, 16.1582], [-1.0424, 5.447, 16.5408]]),
            ([4.871, -3.914, 5.672], [[4.3317, -4.6738, 11.5026], [4.5433, -4.6225, 8.6964], [5.7437, -2.1031, 8.9515]]),
            ([3.584, -5.266, 5.074], [[1.9961, -6.3389, 11.375], [2.5108, -6.2008, 8.5051], [4.5433, -4.6225, 8.6964]]),
        ];
        let baked = |raw: [f32; 3]| -> [f32; 3] { std::array::from_fn(|a| FNV_HEAD_FIT.bake(raw)[a] + MODEL_TO_HEAD[a]) };
        let sub = |a: [f32; 3], b: [f32; 3]| -> [f32; 3] { std::array::from_fn(|i| a[i] - b[i]) };
        let cross = |a: [f32; 3], b: [f32; 3]| [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
        let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        for (head, triangle) in cases {
            let [a, b, c] = triangle.map(baked);
            let ray = sub(head, CENTRE);
            let (e1, e2) = (sub(b, a), sub(c, a));
            let p = cross(ray, e2);
            let inv = 1.0 / dot(e1, p);
            let q = cross(sub(CENTRE, a), e1);
            let along_ray = dot(e2, q) * inv;
            assert!(along_ray >= 1.0, "head vertex {head:?} is outside the crown: hat surface at {along_ray:.3} of the way along its ray");
        }
    }

    #[test]
    fn eyewear_rides_the_converted_face_while_the_crown_keeps_the_whole_head_fit() {
        let frame = |f: [(f32, f32); 3], p: [f32; 3]| -> [f32; 3] { std::array::from_fn(|a| p[a] * f[a].0 + f[a].1) };
        let close = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4);
        let lens = [2.0, 8.0, 6.0];
        assert!(close(FNV_HEAD_FIT.bake(lens), frame(LEGACY_FACE_FRAME, lens)));
        for skull in [[2.0, -6.0, 6.0], [0.0, 8.0, 15.0]] {
            assert!(close(FNV_HEAD_FIT.bake(skull), frame(LEGACY_HEAD_FRAME, skull)));
        }
        let front = frame(LEGACY_FACE_FRAME, lens)[1] - frame(LEGACY_HEAD_FRAME, lens)[1];
        assert!(front > 0.5, "the face frame keeps the lens {front} forward of where the whole-head frame put it");
    }

    /// A helmet skin-tight on HeadHuman (raw head space) must clear FO4's heads (head-bone frame: crown 11.34, back
    /// -6.82, side 5.67) and keep its visor where the face phase puts the face.
    #[test]
    fn oblivion_helmets_cover_fo4_heads_and_keep_their_visors_on_the_converted_face() {
        const MODEL_TO_HEAD: [f32; 3] = [0.0, 0.8818, -120.8437];
        let fit = legacy_head_fit("oblivion", false).unwrap();
        assert!(legacy_head_fit("skyrimse", false).is_none());
        let head = |raw: [f32; 3]| -> [f32; 3] { std::array::from_fn(|a| fit.bake(raw)[a] + MODEL_TO_HEAD[a]) };
        let tolerance = 0.01;
        assert!(head([0.0, 2.0, 13.6])[2] >= 11.34 - tolerance, "crown {:?}", head([0.0, 2.0, 13.6]));
        assert!(head([0.0, -3.75, 5.0])[1] <= -6.82 + tolerance, "back {:?}", head([0.0, -3.75, 5.0]));
        assert!(head([5.59, 2.0, 5.0])[0] >= 5.67 - tolerance, "side {:?}", head([5.59, 2.0, 5.0]));
        for (sex, crown_on_face) in [("male", 13.6 - 3.2023), ("female", 13.6 - 3.6032)] {
            assert!(head([0.0, 2.0, 13.6])[2] > crown_on_face, "{sex} converted crown pokes through");
        }
        let visor = [2.0, 10.5, 6.0];
        let on_face = [visor[0] - 0.0007, visor[1] - 1.956, visor[2] - 3.403];
        assert!(head(visor).iter().zip(on_face).all(|(a, b)| (a - b).abs() < tolerance), "visor {:?} vs face {on_face:?}", head(visor));
    }

    /// A rigid hat must not be baked into FO4 head space here as well as by the rebind's head-share placement.
    #[test]
    fn rigid_legacy_hat_takes_the_fo4_head_frame_once_fully_weighted_to_the_head() {
        let mut nif = NifFile::new("fnv");
        let root = nif.add_block("NiNode", None);
        nif.header.footer_roots = vec![root as i32];
        let shape = nif.add_block("NiTriShape", None);
        nif.blocks[shape].set_field("Translation", NifValue::Vec3([0.0, 0.0, 1.0]));
        let data = nif.add_block("NiTriShapeData", None);
        nif.blocks[data].set_field("Vertices", NifValue::Array(vec![NifValue::Vec3([0.0, 1.0, 16.0]); 3]));
        nif.blocks[data].set_field("Num Vertices", NifValue::UInt(3));
        nif.blocks[shape].set_field("Data", NifValue::Ref(data as i32));
        nif.blocks[root].set_field("Children", NifValue::Array(vec![NifValue::Ref(shape as i32)]));
        assert!(has_no_skin(&nif));
        skin_legacy_headgear(&mut nif).unwrap();
        assert!(!has_no_skin(&nif));
        let skin = crate::skin::source::parse_skin_chain(&nif, shape).unwrap().unwrap();
        assert!(skin.data_influences.iter().all(|weights| weights.slots == vec![(0, 1.0)]));
        assert!(nif.blocks.iter().any(|b| b.get_field("Name") == Some(&NifValue::String("Bip01 Head".into()))));
        let Some(NifValue::Array(vertices)) = nif.blocks[data].get_field("Vertices") else { panic!() };
        let NifValue::Vec3(model) = vertices[0] else { panic!() };

        // The legacy skin conversion repacks it unmoved onto FO4's Head; the rebind then places it.
        let mut fo4 = NifFile::new("fo4");
        let head = fo4.add_block("NiNode", None);
        fo4.blocks[head].set_field("Name", NifValue::String("Head".into()));
        let instance = fo4.add_block("BSSkin::Instance", None);
        fo4.blocks[instance].set_field("Bones", NifValue::Array(vec![NifValue::Ref(head as i32)]));
        let hat = fo4.add_block("BSTriShape", None);
        fo4.blocks[hat].set_field("Skin", NifValue::Ref(instance as i32));
        fo4.blocks[hat].set_field("Vertex Data", NifValue::Array(vec![NifValue::Struct(indexmap::IndexMap::from([
            ("Vertex".to_string(), NifValue::Vec3(model)),
            ("Bone Weights".to_string(), NifValue::Array(vec![NifValue::Float(1.0)])),
            ("Bone Indices".to_string(), NifValue::Array(vec![NifValue::UInt(0)])),
        ]))]));
        let placed = crate::skin_retarget::place_legacy_head_share(&mut fo4, FNV_HEAD_FIT.origin, |p| FNV_HEAD_FIT.bake(p.map(|c| c as f32)).map(f64::from));
        assert_eq!(placed, 1);
        let Some(NifValue::Array(placed)) = fo4.blocks[hat].get_field("Vertex Data") else { panic!() };
        let NifValue::Struct(fields) = &placed[0] else { panic!() };
        let Some(NifValue::Vec3(p)) = fields.get("Vertex") else { panic!() };
        let expected = FNV_HEAD_FIT.bake([0.0, 1.0, 17.0]);
        assert!(p.iter().zip(expected).all(|(a, b)| (a - b).abs() < 1e-3), "crown at {p:?}, one head frame puts it at {expected:?}");
    }

}
