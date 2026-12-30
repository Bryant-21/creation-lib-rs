use std::collections::HashSet;

use crate::convert_file::ConvertFileOptions;
use crate::model::{NifFile, NifValue};
use crate::skin::LegacySkinPolicy;

pub(crate) fn source_rig_options(
    nif: &mut NifFile,
    options: &ConvertFileOptions,
) -> Option<ConvertFileOptions> {
    let marker = nif.blocks.iter().find(|block| {
        block.type_name == "NiStringExtraData"
            && matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == "Prn")
            && matches!(block.get_field("String Data"), Some(NifValue::String(name)) if name == "WeaponBow")
    })?.block_id;
    let rig_root = nif.blocks.iter().find(|block| {
        block.type_name == "NiNode"
            && matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == "Bow_MidBone" || name == "CrossbowRoot")
    })?.block_id;
    let mut owned = HashSet::new();
    let mut pending = vec![rig_root];
    while let Some(id) = pending.pop() {
        if !owned.insert(id) {
            continue;
        }
        if let Some(NifValue::Array(children)) = nif.get_block(id)?.get_field("Children") {
            pending.extend(children.iter().filter_map(|child| match child {
                NifValue::Ref(id) if *id >= 0 => Some(*id as usize),
                _ => None,
            }));
        }
    }
    let mut skinned = false;
    for skin in nif.blocks.iter().filter(|block| {
        matches!(
            block.type_name.as_str(),
            "NiSkinInstance" | "BSDismemberSkinInstance"
        )
    }) {
        let Some(NifValue::Ref(root)) = skin.get_field("Skeleton Root") else {
            return None;
        };
        if !nif.header.footer_roots.contains(root) {
            return None;
        }
        let Some(NifValue::Array(bones)) = skin.get_field("Bones") else {
            return None;
        };
        if bones.is_empty() || !bones.iter().all(|bone| matches!(bone, NifValue::Ref(id) if *id >= 0 && owned.contains(&(*id as usize)))) {
            return None;
        }
        skinned = true;
    }
    if !skinned {
        return None;
    }
    // Skyrim's bow grip follows Shield; Weapon is its arrow/nock. Crossbows
    // follow Weapon. WeaponBow is the source holster for both mesh families.
    let attachment = if matches!(nif.blocks[rig_root].get_field("Name"), Some(NifValue::String(name)) if name == "Bow_MidBone")
    {
        "WeaponLeft"
    } else {
        "Weapon"
    };
    nif.blocks[marker].set_field("String Data", NifValue::String(attachment.into()));
    let mut options = options.clone();
    options.skin_policy = LegacySkinPolicy::PreserveSourceRig;
    options.target_skeleton = None;
    options.auto_skin_reference_body = None;
    options.emit_first_person = false;
    options.first_person_reference = None;
    Some(options)
}

pub fn quat_matrix([x, y, z, w]: [f32; 4]) -> [[f32; 3]; 3] {
    [
        [1.0 - 2.0 * (y * y + z * z), 2.0 * (x * y - z * w), 2.0 * (x * z + y * w)],
        [2.0 * (x * y + z * w), 1.0 - 2.0 * (x * x + z * z), 2.0 * (y * z - x * w)],
        [2.0 * (x * z - y * w), 2.0 * (y * z + x * w), 1.0 - 2.0 * (x * x + y * y)],
    ]
}

/// Skyrim melee weapon and staff NIFs (Prn = WeaponSword/Dagger/Axe/Mace/Back/Staff) hang off a sheath node FO4
/// does not have, so their parent becomes Weapon. Returns whether the marker was restamped.
pub(crate) fn retarget_sheath_parent(nif: &mut NifFile) -> bool {
    let Some(marker) = nif.blocks.iter().position(|block| {
        block.type_name == "NiStringExtraData"
            && matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == "Prn")
    }) else {
        return false;
    };
    // Some staves sheathe on SHIELD, the back node shields use; under meshes\weapons it is a staff, which the shield
    // alignment would otherwise turn.
    // shortcut: the file name tells the Ebony, Blades and Spiked shields and the torch, which hangs in the left hand
    // like them, from the staves; pass the record's role if a staff ever names itself one.
    let under_weapons = nif.path.as_deref().is_some_and(|path| {
        let components: Vec<_> = path.components().filter_map(|component| component.as_os_str().to_str()).collect();
        let left_hand = path.file_stem().and_then(|stem| stem.to_str()).map(str::to_ascii_lowercase).is_some_and(|stem| stem.contains("shield") || stem.contains("torch"));
        !left_hand && components.windows(2).any(|pair| pair[0].eq_ignore_ascii_case("meshes") && pair[1].eq_ignore_ascii_case("weapons"))
    });
    if !matches!(nif.blocks[marker].get_field("String Data"), Some(NifValue::String(parent))
        if matches!(parent.to_ascii_lowercase().as_str(), "weaponsword" | "weapondagger" | "weaponaxe" | "weaponmace" | "weaponback" | "weaponstaff")
            || under_weapons && parent.eq_ignore_ascii_case("shield"))
    {
        return false;
    }
    let Some(root_id) = nif.header.footer_roots.first().and_then(|root| usize::try_from(*root).ok()) else {
        return false;
    };
    // A marker a child node also lists stays as it is: the melee root normalization gives the root its own WEAPON one.
    let shared = nif.blocks.iter().enumerate().any(|(id, block)| {
        id != root_id
            && matches!(block.get_field("Extra Data List"), Some(NifValue::Array(values))
                if values.iter().any(|value| value.as_i64() == marker as i64))
    });
    if !shared {
        nif.blocks[marker].set_field("String Data", NifValue::String("Weapon".into()));
    }
    !shared
}

/// Oblivion weapons hang off SideWeapon/BackWeapon, sheath nodes FO4 does not have. Drawn, a bow (the meshes with an
/// ArrowBone) takes WeaponLeft like Skyrim's; every other weapon takes Weapon. Bows and staffs get the basis that
/// seats them in FO4's hand, melee takes FO4's melee axes; `melee_weapon` (from the record) seats a NIF with no
/// sheath node as melee too. Returns the new parent.
pub(crate) fn retarget_oblivion_sheath_parent(nif: &mut NifFile, melee_weapon: bool) -> Option<&'static str> {
    let (marker, parent, name, rotation) = oblivion_weapon_seat(nif, melee_weapon)?;
    let marker = marker.unwrap_or_else(|| add_root_prn(nif));
    nif.blocks[marker].set_field("String Data", NifValue::String(parent.into()));
    if crate::tes_shield::insert_root_basis(nif, name, rotation, [0.0; 3], true) {
        nif.rebuild_header();
    }
    Some(parent)
}

/// How [`retarget_oblivion_sheath_parent`] seats an Oblivion weapon NIF: its `Prn` marker (`None`: the root gets
/// one), the FO4 parent, the basis node's name and its basis. The record pass reads it to turn placed refs of the
/// model back by that basis.
pub fn oblivion_weapon_seat(nif: &NifFile, melee_weapon: bool) -> Option<(Option<usize>, &'static str, &'static str, [f32; 4])> {
    let melee = ("Weapon", "B21_TES_OblivionMelee", crate::tes_shield::OBLIVION_MELEE_BASIS);
    let root = nif.header.footer_roots.first().and_then(|root| usize::try_from(*root).ok()).filter(|root| *root < nif.blocks.len());
    let prn = |block: &crate::model::NifBlock| {
        block.type_name == "NiStringExtraData" && matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == "Prn")
    };
    let sheath = nif.blocks.iter().position(|block| {
        prn(block)
            && matches!(block.get_field("String Data"), Some(NifValue::String(parent))
                if parent.eq_ignore_ascii_case("SideWeapon") || parent.eq_ignore_ascii_case("BackWeapon"))
    });
    let Some(marker) = sheath else {
        // Without a Prn FO4 hangs a melee WEAP off its type's bone (SwordBone, AxeBone...), which its skeleton lacks.
        let root = root.filter(|_| melee_weapon)?;
        let root_prn = match nif.blocks[root].get_field("Extra Data List") {
            Some(NifValue::Array(extras)) => extras.iter().filter_map(|extra| usize::try_from(extra.as_i64()).ok())
                .find(|&extra| nif.blocks.get(extra).is_some_and(prn)),
            _ => None,
        };
        let (parent, name, rotation) = melee;
        return Some((root_prn, parent, name, rotation));
    };
    let bow = nif.blocks.iter().any(|block| matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == "ArrowBone"));
    let staff = root.is_some_and(|root| matches!(nif.blocks[root].get_field("Name"), Some(NifValue::String(name)) if name.to_ascii_lowercase().starts_with("staff")));
    let (parent, name, rotation) = if bow {
        ("WeaponLeft", "B21_TES_OblivionBow", crate::tes_shield::OBLIVION_BOW_BASIS)
    } else if staff {
        ("Weapon", "B21_TES_OblivionStaff", crate::tes_shield::OBLIVION_STAFF_BASIS)
    } else {
        melee
    };
    Some((Some(marker), parent, name, rotation))
}

fn add_root_prn(nif: &mut NifFile) -> usize {
    let root = nif.header.footer_roots[0] as usize;
    let marker = nif.add_block("NiStringExtraData", None);
    nif.blocks[marker].set_field("Name", NifValue::String("Prn".into()));
    let mut extras = match nif.blocks[root].get_field("Extra Data List") {
        Some(NifValue::Array(extras)) => extras.clone(),
        _ => Vec::new(),
    };
    extras.push(NifValue::Ref(marker as i32));
    nif.blocks[root].set_field("Num Extra Data List", NifValue::UInt(extras.len() as u64));
    nif.blocks[root].set_field("Extra Data List", NifValue::Array(extras));
    marker
}

fn refs(value: &NifValue, out: &mut Vec<usize>) {
    match value {
        NifValue::Ref(id) if *id >= 0 => out.push(*id as usize),
        NifValue::Array(values) => values.iter().for_each(|v| refs(v, out)),
        NifValue::Struct(fields) => fields.values().for_each(|v| refs(v, out)),
        _ => {}
    }
}

fn reachable(nif: &NifFile, starts: impl IntoIterator<Item = usize>) -> HashSet<usize> {
    let mut seen = HashSet::new();
    let mut pending: Vec<usize> = starts.into_iter().collect();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        if let Some(block) = nif.blocks.get(id) {
            for value in block.fields.values() {
                refs(value, &mut pending);
            }
        }
    }
    seen
}

fn is_tes_melee(nif: &NifFile) -> bool {
    nif.blocks.iter().any(|block| {
        block.type_name == "NiStringExtraData"
            && matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == "Prn")
            && matches!(block.get_field("String Data"), Some(NifValue::String(parent))
                if matches!(parent.to_ascii_lowercase().as_str(),
                    "weaponsword" | "weapondagger" | "weaponaxe" | "weaponmace" | "weaponback" | "sideweapon" | "backweapon"))
    })
}

fn shape_name(block: &crate::model::NifBlock) -> Option<String> {
    match block.get_field("Name") {
        Some(NifValue::String(name)) => Some(name.trim_end_matches(['\0', '\r', '\n']).to_ascii_lowercase()),
        _ => None,
    }
}

fn shader_type<'a>(nif: &'a NifFile, shape: &crate::model::NifBlock) -> Option<&'a str> {
    let id = usize::try_from(shape.get_field("Shader Property")?.as_i64()).ok()?;
    nif.blocks.get(id).map(|block| block.type_name.as_str())
}

/// Skyrim and Oblivion melee weapons carry a scabbard (`Scb`, which their engines move onto the sheath; FO4 has none),
/// and Skyrim's two blood overlays per blade: a lit one and an effect-shader wet layer. FO4 blades carry one lit blood
/// shape (see `use_fo4_weapon_blood`), so the scabbard and the effect layer go. Returns the shapes removed.
pub(crate) fn strip_sheath_and_blood_effects(nif: &mut NifFile) -> usize {
    if !is_tes_melee(nif) {
        return 0;
    }
    let shapes: Vec<usize> = nif
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| {
            shape_name(block).is_some_and(|name| {
                name == "scb" || (name.contains("blood") && shader_type(nif, block) == Some("BSEffectShaderProperty"))
            })
        })
        .map(|(id, _)| id)
        .collect();
    if shapes.is_empty() {
        return 0;
    }
    for block in &mut nif.blocks {
        if let Some(NifValue::Array(children)) = block.fields.get_mut("Children") {
            let before = children.len();
            children.retain(|child| !shapes.iter().any(|id| child.as_i64() == *id as i64));
            if children.len() != before {
                let count = children.len() as u64;
                block.set_field("Num Children", NifValue::UInt(count));
            }
        }
    }
    let kept = reachable(nif, nif.header.footer_roots.iter().filter_map(|id| usize::try_from(*id).ok()).collect::<Vec<_>>());
    let mut removed: Vec<usize> = reachable(nif, shapes.iter().copied()).into_iter().filter(|id| !kept.contains(id)).collect();
    removed.sort_unstable();
    nif.remove_blocks(&removed);
    nif.rebuild_header();
    shapes.len()
}

const FO4_WEAPON_BLOOD_MATERIAL: &str = "Materials\\Blood\\BloodWeapon.BGSM";
const FO4_WEAPON_BLOOD_TEXTURES: [&str; 10] = [
    "textures\\Blood\\BloodEdge01_d.dds",
    "textures\\Blood\\BloodEdge01_n.dds",
    "",
    "",
    "textures\\Shared\\Cubemaps\\BloodHighlightCube.dds",
    "",
    "",
    "",
    "",
    "",
];
const SLSF1_DECAL: u64 = 1 << 26;
const SLSF1_DYNAMIC_DECAL: u64 = 1 << 27;
/// Vanilla blade blood alpha: blending on, alpha test off until the engine sets it.
const FO4_WEAPON_BLOOD_ALPHA_FLAGS: u64 = 20547;

/// Gives each lit Skyrim blood overlay the vanilla FO4 blade-blood setup: the shared `BloodWeapon.BGSM`, Decal +
/// Dynamic_Decal, and a blended NiAlphaProperty (the engine fades it by alpha test ref (1 - amount) * 255). Run
/// after material synthesis, which would rename the shader. Returns the shapes converted.
pub(crate) fn use_fo4_weapon_blood(nif: &mut NifFile) -> usize {
    if !is_tes_melee(nif) {
        return 0;
    }
    let shapes: Vec<usize> = nif
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| {
            shape_name(block).is_some_and(|name| name.contains("blood"))
                && shader_type(nif, block) == Some("BSLightingShaderProperty")
        })
        .map(|(id, _)| id)
        .collect();
    let property = |nif: &NifFile, shape: usize, field: &str| {
        nif.blocks[shape].get_field(field).and_then(|value| usize::try_from(value.as_i64()).ok())
    };
    for &shape in &shapes {
        let Some(shader) = property(nif, shape, "Shader Property") else { continue };
        let flags = match nif.blocks[shader].get_field("Shader Flags 1") {
            Some(NifValue::UInt(value)) => *value,
            Some(NifValue::Int(value)) => *value as u64,
            _ => 0,
        };
        let block = &mut nif.blocks[shader];
        block.set_field("Name", NifValue::String(FO4_WEAPON_BLOOD_MATERIAL.into()));
        block.set_field("Shader Flags 1", NifValue::UInt(flags | SLSF1_DECAL | SLSF1_DYNAMIC_DECAL));
        if let Some(set) = nif.blocks[shader].get_field("Texture Set").and_then(|value| usize::try_from(value.as_i64()).ok()) {
            let textures = FO4_WEAPON_BLOOD_TEXTURES.iter().map(|path| NifValue::String((*path).into())).collect();
            nif.blocks[set].set_field("Num Textures", NifValue::UInt(FO4_WEAPON_BLOOD_TEXTURES.len() as u64));
            nif.blocks[set].set_field("Textures", NifValue::Array(textures));
        }
        let alpha = match property(nif, shape, "Alpha Property") {
            Some(alpha) => alpha,
            None => {
                let alpha = nif.add_block("NiAlphaProperty", None);
                nif.blocks[alpha].set_field("Name", NifValue::String(String::new()));
                nif.blocks[alpha].set_field("Extra Data List", NifValue::Array(vec![]));
                nif.blocks[alpha].set_field("Controller", NifValue::Ref(-1));
                nif.blocks[shape].set_field("Alpha Property", NifValue::Ref(alpha as i32));
                alpha
            }
        };
        nif.blocks[alpha].set_field("Flags", NifValue::UInt(FO4_WEAPON_BLOOD_ALPHA_FLAGS));
        nif.blocks[alpha].set_field("Threshold", NifValue::UInt(128));
    }
    if !shapes.is_empty() {
        nif.rebuild_header();
    }
    shapes.len()
}

fn named(nif: &NifFile, name: &str) -> Option<usize> {
    nif.blocks.iter().position(|block| {
        matches!(block.get_field("Name"), Some(NifValue::String(n)) if n.trim_end_matches('\0').eq_ignore_ascii_case(name))
    })
}

fn local_transform(nif: &NifFile, id: usize) -> ([f32; 3], [[f32; 3]; 3]) {
    let block = &nif.blocks[id];
    let translation = match block.get_field("Translation") {
        Some(NifValue::Vec3(v)) => *v,
        Some(NifValue::Struct(f)) => ["x", "y", "z"].map(|k| match f.get(k) {
            Some(NifValue::Float(v)) => *v as f32,
            _ => 0.0,
        }),
        _ => [0.0; 3],
    };
    let rotation = match block.get_field("Rotation") {
        Some(NifValue::Matrix33(m)) => *m,
        // Same row layout as legacy_weapon::read_rotation: row r = (m1r, m2r, m3r).
        Some(NifValue::Struct(f)) => {
            let get = |k: &str| match f.get(k) {
                Some(NifValue::Float(v)) => *v as f32,
                _ => 0.0,
            };
            [1, 2, 3].map(|r| [1, 2, 3].map(|c| get(&format!("m{c}{r}"))))
        }
        _ => [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
    };
    (translation, rotation)
}

fn mul(m: &[[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    m.map(|row| row[0] * v[0] + row[1] * v[1] + row[2] * v[2])
}

/// Position of `id` in the frame of its ancestor `frame` (unit scale, as Skyrim bow rigs are).
fn position_in(nif: &NifFile, parents: &std::collections::HashMap<usize, usize>, id: usize, frame: usize) -> Option<[f32; 3]> {
    let mut point = [0.0; 3];
    let mut node = id;
    while node != frame {
        let (t, r) = local_transform(nif, node);
        let p = mul(&r, point);
        point = [p[0] + t[0], p[1] + t[1], p[2] + t[2]];
        node = *parents.get(&node)?;
    }
    Some(point)
}

/// Skyrim bows and crossbows have no emitter; FO4 launches from ProjectileNode with +Y along the shot. The shot
/// leaves the grip (bow) or the limb roots (crossbow) away from the string. Returns the rig root it was added under.
pub(crate) fn add_ranged_projectile_node(nif: &mut NifFile) -> Option<&'static str> {
    if named(nif, "ProjectileNode").is_some() {
        return None;
    }
    let (rig, front_bones, tip_bones): (&'static str, &[&str], [&str; 2]) = if named(nif, "Bow_MidBone").is_some() {
        ("Bow_MidBone", &[], ["Bow_StringBone1", "Bow_StringBone2"])
    } else if named(nif, "CrossbowRoot").is_some() {
        ("CrossbowRoot", &["CrossBowBone_R01", "CrossBowBone_L01"], ["StringR", "StringL"])
    } else {
        return None;
    };
    let root = named(nif, rig)?;
    let mut parents = std::collections::HashMap::new();
    for (id, block) in nif.blocks.iter().enumerate() {
        if let Some(NifValue::Array(children)) = block.get_field("Children") {
            for child in children.iter().filter_map(|c| usize::try_from(c.as_i64()).ok()) {
                parents.insert(child, id);
            }
        }
    }
    let at = |name: &str| position_in(nif, &parents, named(nif, name)?, root);
    let mut front = [0.0; 3];
    for bone in front_bones {
        let p = at(bone)?;
        front = [0, 1, 2].map(|k| front[k] + p[k] / front_bones.len() as f32);
    }
    let (a, b) = (at(tip_bones[0])?, at(tip_bones[1])?);
    let unit = |v: [f32; 3]| {
        let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        (l > 1e-4).then(|| v.map(|c| c / l))
    };
    let span = unit([0, 1, 2].map(|k| b[k] - a[k]))?;
    let back = [0, 1, 2].map(|k| front[k] - (a[k] + b[k]) * 0.5);
    let along = back[0] * span[0] + back[1] * span[1] + back[2] * span[2];
    let y = unit([0, 1, 2].map(|k| back[k] - along * span[k]))?;
    let x = span;
    let z = [x[1] * y[2] - x[2] * y[1], x[2] * y[0] - x[0] * y[2], x[0] * y[1] - x[1] * y[0]];
    // Columns are the node's axes in the rig frame (p' = M * p).
    let rotation = [[x[0], y[0], z[0]], [x[1], y[1], z[1]], [x[2], y[2], z[2]]];
    let node = nif.add_block("NiNode", None);
    let block = &mut nif.blocks[node];
    block.set_field("Name", NifValue::String("ProjectileNode".into()));
    block.set_field("Flags", NifValue::UInt(14));
    block.set_field("Translation", NifValue::Vec3(front));
    block.set_field("Rotation", NifValue::Matrix33(rotation));
    block.set_field("Scale", NifValue::Float(1.0));
    block.set_field("Controller", NifValue::Ref(-1));
    block.set_field("Collision Object", NifValue::Ref(-1));
    block.set_field("Num Children", NifValue::UInt(0));
    block.set_field("Children", NifValue::Array(vec![]));
    let rig_block = &mut nif.blocks[root];
    let mut children = match rig_block.get_field("Children") {
        Some(NifValue::Array(c)) => c.clone(),
        _ => vec![],
    };
    children.push(NifValue::Ref(node as i32));
    rig_block.set_field("Num Children", NifValue::UInt(children.len() as u64));
    rig_block.set_field("Children", NifValue::Array(children));
    nif.rebuild_header();
    Some(rig)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn melee_strip_removes_scabbard_and_blood_but_keeps_the_blade() {
        let mut nif = NifFile::new("fo4");
        let root = nif.add_block("BSFadeNode", None);
        let marker = nif.add_block("NiStringExtraData", None);
        let scb = nif.add_block("BSTriShape", None);
        let scb_shader = nif.add_block("BSLightingShaderProperty", None);
        let blade = nif.add_block("BSTriShape", None);
        let blade_shader = nif.add_block("BSLightingShaderProperty", None);
        nif.header.footer_roots = vec![root as i32];
        nif.blocks[marker].set_field("Name", NifValue::String("Prn".into()));
        nif.blocks[marker].set_field("String Data", NifValue::String("WeaponSword".into()));
        nif.blocks[root].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(marker as i32)]));
        nif.blocks[root].set_field("Children", NifValue::Array(vec![NifValue::Ref(scb as i32), NifValue::Ref(blade as i32)]));
        nif.blocks[scb].set_field("Name", NifValue::String("Scb".into()));
        nif.blocks[scb].set_field("Shader Property", NifValue::Ref(scb_shader as i32));
        nif.blocks[blade].set_field("Name", NifValue::String("IronLongSword01:0".into()));
        nif.blocks[blade].set_field("Shader Property", NifValue::Ref(blade_shader as i32));
        let before = nif.blocks.len();
        assert_eq!(strip_sheath_and_blood_effects(&mut nif), 1);
        assert_eq!(nif.blocks.len(), before - 2, "scabbard shape and its shader go");
        assert!(named(&nif, "Scb").is_none());
        let blade = named(&nif, "IronLongSword01:0").unwrap();
        let root = nif.header.footer_roots[0] as usize;
        assert_eq!(nif.blocks[root].get_field("Children"), Some(&NifValue::Array(vec![NifValue::Ref(blade as i32)])));
        assert!(matches!(nif.blocks[blade].get_field("Shader Property"), Some(NifValue::Ref(id)) if nif.blocks[*id as usize].type_name == "BSLightingShaderProperty"));
    }

    #[test]
    fn melee_blood_keeps_the_lit_overlay_on_fo4_weapon_blood_and_drops_the_effect_layer() {
        let mut nif = NifFile::new("fo4");
        let root = nif.add_block("BSFadeNode", None);
        let marker = nif.add_block("NiStringExtraData", None);
        nif.header.footer_roots = vec![root as i32];
        nif.blocks[marker].set_field("Name", NifValue::String("Prn".into()));
        nif.blocks[marker].set_field("String Data", NifValue::String("WeaponMace".into()));
        nif.blocks[root].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(marker as i32)]));
        let mut children = Vec::new();
        for (name, shader) in [
            ("MaceBloodFX\r", "BSEffectShaderProperty"),
            ("MaceBloodLighting\r", "BSLightingShaderProperty"),
            ("IronMace:0\r", "BSLightingShaderProperty"),
        ] {
            let shape = nif.add_block("BSTriShape", None);
            let property = nif.add_block(shader, None);
            let set = nif.add_block("BSShaderTextureSet", None);
            let alpha = nif.add_block("NiAlphaProperty", None);
            nif.blocks[shape].set_field("Name", NifValue::String(name.into()));
            nif.blocks[shape].set_field("Shader Property", NifValue::Ref(property as i32));
            nif.blocks[shape].set_field("Alpha Property", NifValue::Ref(alpha as i32));
            nif.blocks[property].set_field("Name", NifValue::String("materials\\b21\\x.bgsm".into()));
            nif.blocks[property].set_field("Shader Flags 1", NifValue::UInt(1));
            nif.blocks[property].set_field("Texture Set", NifValue::Ref(set as i32));
            children.push(NifValue::Ref(shape as i32));
        }
        nif.blocks[root].set_field("Children", NifValue::Array(children));
        assert_eq!(strip_sheath_and_blood_effects(&mut nif), 1);
        assert!(named(&nif, "MaceBloodFX\r").is_none());
        assert_eq!(use_fo4_weapon_blood(&mut nif), 1);
        let blood = named(&nif, "MaceBloodLighting\r").unwrap();
        let field = |id: usize, name: &str| usize::try_from(nif.blocks[id].get_field(name).unwrap().as_i64()).unwrap();
        let shader = field(blood, "Shader Property");
        assert_eq!(nif.blocks[shader].get_field("Name"), Some(&NifValue::String(FO4_WEAPON_BLOOD_MATERIAL.into())));
        assert_eq!(nif.blocks[shader].get_field("Shader Flags 1"), Some(&NifValue::UInt(1 | SLSF1_DECAL | SLSF1_DYNAMIC_DECAL)));
        let alpha = field(blood, "Alpha Property");
        assert_eq!(nif.blocks[alpha].get_field("Flags"), Some(&NifValue::UInt(20547)));
        let set = field(shader, "Texture Set");
        assert!(matches!(nif.blocks[set].get_field("Textures"), Some(NifValue::Array(t)) if t[0] == NifValue::String("textures\\Blood\\BloodEdge01_d.dds".into())));
        let mace = named(&nif, "IronMace:0\r").unwrap();
        let mace_shader = field(mace, "Shader Property");
        assert_eq!(nif.blocks[mace_shader].get_field("Name"), Some(&NifValue::String("materials\\b21\\x.bgsm".into())), "the blade keeps its material");
    }

    #[test]
    fn oblivion_sword_drops_its_scabbard_node_and_keeps_the_shared_material() {
        let mut nif = NifFile::new("oblivion");
        let root = nif.add_block("NiNode", None);
        nif.header.footer_roots = vec![root as i32];
        let marker = nif.add_block("NiStringExtraData", None);
        nif.blocks[marker].set_field("Name", NifValue::String("Prn".into()));
        nif.blocks[marker].set_field("String Data", NifValue::String("SideWeapon".into()));
        nif.blocks[root].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(marker as i32)]));
        let texture = nif.add_block("NiTexturingProperty", None);
        let scabbard_node = nif.add_block("NiNode", None);
        nif.blocks[scabbard_node].set_field("Name", NifValue::String("Scb".into()));
        let scabbard = nif.add_block("NiTriStrips", None);
        nif.blocks[scabbard].set_field("Name", NifValue::String("Scb:0".into()));
        nif.blocks[scabbard].set_field("Properties", NifValue::Array(vec![NifValue::Ref(texture as i32)]));
        nif.blocks[scabbard_node].set_field("Children", NifValue::Array(vec![NifValue::Ref(scabbard as i32)]));
        let blade = nif.add_block("NiTriStrips", None);
        nif.blocks[blade].set_field("Name", NifValue::String("LongSword:0".into()));
        nif.blocks[blade].set_field("Properties", NifValue::Array(vec![NifValue::Ref(texture as i32)]));
        nif.blocks[root].set_field("Children", NifValue::Array(vec![NifValue::Ref(scabbard_node as i32), NifValue::Ref(blade as i32)]));

        assert_eq!(strip_sheath_and_blood_effects(&mut nif), 1);
        assert!(named(&nif, "Scb").is_none() && named(&nif, "Scb:0").is_none());
        let blade = named(&nif, "LongSword:0").expect("the blade stays");
        let Some(NifValue::Array(properties)) = nif.blocks[blade].get_field("Properties") else { panic!() };
        let texture = usize::try_from(properties[0].as_i64()).unwrap();
        assert_eq!(nif.blocks[texture].type_name, "NiTexturingProperty");
    }

    #[test]
    fn bow_projectile_node_points_from_string_to_grip() {
        let mut nif = NifFile::new("fo4");
        let root = nif.add_block("BSFadeNode", None);
        let mid = nif.add_block("NiNode", None);
        let lo = nif.add_block("NiNode", None);
        let up = nif.add_block("NiNode", None);
        nif.header.footer_roots = vec![root as i32];
        nif.blocks[root].set_field("Children", NifValue::Array(vec![NifValue::Ref(mid as i32)]));
        nif.blocks[mid].set_field("Name", NifValue::String("Bow_MidBone".into()));
        nif.blocks[mid].set_field("Children", NifValue::Array(vec![NifValue::Ref(lo as i32), NifValue::Ref(up as i32)]));
        nif.blocks[lo].set_field("Name", NifValue::String("Bow_StringBone1".into()));
        nif.blocks[lo].set_field("Translation", NifValue::Vec3([30.0, -5.0, 0.0]));
        nif.blocks[up].set_field("Name", NifValue::String("Bow_StringBone2".into()));
        nif.blocks[up].set_field("Translation", NifValue::Vec3([-30.0, -5.0, 0.0]));
        assert_eq!(add_ranged_projectile_node(&mut nif), Some("Bow_MidBone"));
        let node = named(&nif, "ProjectileNode").unwrap();
        let (t, r) = local_transform(&nif, node);
        assert_eq!(t, [0.0; 3]);
        let y = mul(&r, [0.0, 1.0, 0.0]);
        assert!((y[1] - 1.0).abs() < 1e-5, "{y:?}");
        assert_eq!(add_ranged_projectile_node(&mut nif), None);
    }

    #[test]
    fn staff_sheath_parents_become_the_weapon_bone_and_shields_keep_theirs() {
        for (path, parent, restamped) in [
            ("skyrimse/meshes/weapons/staff/staff01.nif", "WeaponStaff", true),
            ("skyrimse/meshes/weapons/forsworn/forswornstaff.nif", "SHIELD", true),
            ("skyrimse/meshes/armor/iron/ironshield.nif", "SHIELD", false),
            ("skyrimse/meshes/weapons/ebony/ebonyshield.nif", "SHIELD", false),
            ("skyrimse/meshes/weapons/torch/torch.nif", "SHIELD", false),
        ] {
            let mut nif = NifFile::new("skyrimse");
            nif.path = Some(path.into());
            let root = nif.add_block("BSFadeNode", None);
            let marker = nif.add_block("NiStringExtraData", None);
            nif.header.footer_roots = vec![root as i32];
            nif.blocks[marker].set_field("Name", NifValue::String("Prn".into()));
            nif.blocks[marker].set_field("String Data", NifValue::String(parent.into()));
            assert_eq!(retarget_sheath_parent(&mut nif), restamped, "{path}");
            let expected = if restamped { "Weapon" } else { parent };
            assert_eq!(nif.blocks[marker].get_field("String Data"), Some(&NifValue::String(expected.into())), "{path}");
            assert_eq!(crate::tes_shield::is_shield(&nif), !restamped, "{path}: only the shield is aligned as one");
        }
    }

    fn bow_fixture() -> NifFile {
        let mut nif = NifFile::new("skyrimse");
        let marker = nif.add_block("NiStringExtraData", None);
        nif.blocks[marker].set_field("Name", NifValue::String("Prn".into()));
        nif.blocks[marker].set_field("String Data", NifValue::String("WeaponBow".into()));
        let root = nif.add_block("NiNode", None);
        nif.blocks[root].set_field("Name", NifValue::String("Bow_MidBone".into()));
        let skin = nif.add_block("NiSkinInstance", None);
        nif.blocks[skin].set_field("Skeleton Root", NifValue::Ref(0));
        nif.blocks[skin].set_field("Bones", NifValue::Array(vec![NifValue::Ref(root as i32)]));
        nif
    }

    #[test]
    fn bow_rig_disables_humanoid_rebinding_and_body_weight_transfer() {
        let mut nif = bow_fixture();
        let original = ConvertFileOptions {
            target_skeleton: Some("human.nif".into()),
            auto_skin_reference_body: Some("body.nif".into()),
            emit_first_person: true,
            first_person_reference: Some("arms.nif".into()),
            ..Default::default()
        };
        let selected = source_rig_options(&mut nif, &original).unwrap();
        assert_eq!(selected.skin_policy, LegacySkinPolicy::PreserveSourceRig);
        assert!(selected.target_skeleton.is_none());
        assert!(selected.auto_skin_reference_body.is_none());
        assert!(!selected.emit_first_person);
        assert!(selected.first_person_reference.is_none());
        assert!(original.target_skeleton.is_some());
        assert_eq!(
            nif.blocks[1].get_field("String Data"),
            Some(&NifValue::String("WeaponLeft".into()))
        );
    }

    #[test]
    fn oblivion_weapons_take_fo4_hand_bones_and_their_bases() {
        let weapon = |root_name: &str, sheath: &str, rig: Option<&str>| {
            let mut nif = NifFile::new("oblivion");
            let root = nif.add_block("NiNode", None);
            nif.header.footer_roots = vec![root as i32];
            nif.blocks[root].set_field("Name", NifValue::String(root_name.into()));
            nif.blocks[root].set_field("Scale", NifValue::Float(1.0));
            let marker = nif.add_block("NiStringExtraData", None);
            nif.blocks[marker].set_field("Name", NifValue::String("Prn".into()));
            nif.blocks[marker].set_field("String Data", NifValue::String(sheath.into()));
            nif.blocks[root].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(marker as i32)]));
            let mesh = nif.add_block("NiNode", None);
            nif.blocks[mesh].set_field("Name", NifValue::String(rig.unwrap_or("Mesh").into()));
            nif.blocks[root].set_field("Children", NifValue::Array(vec![NifValue::Ref(mesh as i32)]));
            (nif, root, marker, mesh)
        };
        let parent = |nif: &NifFile, marker: usize| nif.blocks[marker].get_field("String Data").cloned();
        // The mesh's world rotation must be the shipped basis (the root stays identity at Oblivion's scale).
        let seated = |nif: &NifFile, mesh: usize, basis: [f32; 4]| {
            let world = nif.world_transform(mesh);
            let expected = quat_matrix(basis);
            (0..3).all(|i| (0..3).all(|j| (world.rotation[i][j] - f64::from(expected[i][j])).abs() < 1e-5))
                && (world.scale - 1.0).abs() < 1e-6
        };

        let (mut bow, root, marker, mesh) = weapon("Bow", "BackWeapon", Some("ArrowBone"));
        assert_eq!(retarget_oblivion_sheath_parent(&mut bow, false), Some("WeaponLeft"));
        assert_eq!(parent(&bow, marker), Some(NifValue::String("WeaponLeft".into())));
        assert!(seated(&bow, mesh, crate::tes_shield::OBLIVION_BOW_BASIS));
        assert_eq!(bow.blocks[root].get_field("Scale"), Some(&NifValue::Float(1.0)), "the mesh keeps Oblivion's scale");

        let (mut staff, _, marker, mesh) = weapon("StaffNovice01", "BackWeapon", None);
        assert_eq!(retarget_oblivion_sheath_parent(&mut staff, false), Some("Weapon"));
        assert_eq!(parent(&staff, marker), Some(NifValue::String("Weapon".into())));
        assert!(seated(&staff, mesh, crate::tes_shield::OBLIVION_STAFF_BASIS));

        for sheath in ["SideWeapon", "BackWeapon"] {
            let (mut melee, _, marker, mesh) = weapon("Claymore", sheath, None);
            assert_eq!(retarget_oblivion_sheath_parent(&mut melee, false), Some("Weapon"));
            assert_eq!(parent(&melee, marker), Some(NifValue::String("Weapon".into())));
            assert!(seated(&melee, mesh, crate::tes_shield::OBLIVION_MELEE_BASIS));
        }

        let (mut helmet, _, marker, _) = weapon("Helmet", "Bip01 Head", None);
        assert_eq!(retarget_oblivion_sheath_parent(&mut helmet, false), None);
        assert_eq!(parent(&helmet, marker), Some(NifValue::String("Bip01 Head".into())));

        let (mut hoe, _, marker, mesh) = weapon("Hoe", "Weapon", None);
        assert_eq!(retarget_oblivion_sheath_parent(&mut hoe.clone(), false), None, "only the record says it is a weapon");
        assert_eq!(retarget_oblivion_sheath_parent(&mut hoe, true), Some("Weapon"));
        assert_eq!(parent(&hoe, marker), Some(NifValue::String("Weapon".into())));
        assert!(seated(&hoe, mesh, crate::tes_shield::OBLIVION_MELEE_BASIS));

        let (mut fork, root, marker, mesh) = weapon("Dagger", "Weapon", None);
        fork.blocks[marker].set_field("Name", NifValue::String("Unrelated".into()));
        assert_eq!(retarget_oblivion_sheath_parent(&mut fork, true), Some("Weapon"));
        let Some(NifValue::Array(extras)) = fork.blocks[root].get_field("Extra Data List").cloned() else { panic!() };
        let prn = extras.iter().map(|extra| &fork.blocks[extra.as_i64() as usize])
            .find(|block| block.get_field("Name") == Some(&NifValue::String("Prn".into()))).expect("the root gets a Prn");
        assert_eq!(prn.get_field("String Data"), Some(&NifValue::String("Weapon".into())));
        assert_eq!(fork.blocks[root].get_field("Num Extra Data List"), Some(&NifValue::UInt(2)));
        assert_eq!(fork.blocks[marker].get_field("String Data"), Some(&NifValue::String("Weapon".into())), "other extra data stays");
        assert!(seated(&fork, mesh, crate::tes_shield::OBLIVION_MELEE_BASIS));
    }

}
