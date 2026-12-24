//! Both games attach the Pip-Boy rigidly through a `Prn` string on the NIF root: FO3/FNV to `Bip01 L ForeTwist`, FO4 to
//! `PipboyBone` (a child of `LArm_ForeArm3`). The converted mesh is re-anchored from ForeTwist onto PipboyBone by a
//! similarity built from each skeleton's left forearm frame (origin at the elbow, `x` toward the wrist, `y` the wrist →
//! thumb direction orthogonalized to `x`) with uniform scale `|W₄−E₄| / |W₁−E₁|`, composed onto every child of the root.
//!
//! The lit FNV screen becomes `Screen:0` with vanilla's shader and textures (the unlit copy is removed) and its UV axes are
//! matched to vanilla's. In 3rd person the model is shifted across the forearm and scaled about its elbow end until its
//! outermost surface stands [`ARM_GAP`] off the FO4 male and female forearms it covers.

use crate::model::{NifFile, NifValue};
use crate::operations::access::{triangle_indices, vertex_positions};
use crate::operations::copy::{collect_dependency_tree, copy_blocks};
use crate::operations::nif_file_ext::Transform;
use crate::skeleton_repose::{BindMatrix, set_local};

pub const FO4_ATTACH_BONE: &str = "PipboyBone";
pub const SCREEN_SHAPE: &str = "Screen:0";
/// First person: `ScreenLit:8` and `pipboyscreen:0`; third person: `ScreenLit:0` alone.
const LEGACY_LIT_SCREEN: &str = "screenlit:";
const LEGACY_UNLIT_SCREEN: &str = "pipboyscreen:";
/// These lie in front of the screen and wash out the menu; nothing in FO4 switches the haze off.
const LEGACY_SCREEN_OVERLAYS: [&str; 2] = ["glare:", "pipboylighteffect:"];
/// The source lights only the open tab's button; nothing in FO4 switches them, so all three would glow over the labels.
const LEGACY_BUTTON_GLOWS: [&str; 3] = ["statsglow:", "itemsglow:", "dataglow:"];
/// While the Pip-Boy light is on, `PlayerCharacter::ShowHidePipboyFX` shows the worn model's shapes named for
/// `strPipboyScreenGlowEffect` (this by default) in the Pip-Boy colour, and hides them again when it goes off.
pub const SCREEN_GLOW: &str = "ScreenGlowEffect01";

#[derive(Clone, Copy, Debug)]
pub struct ArmBones {
    pub elbow: &'static str,
    pub wrist: &'static str,
    pub thumb: &'static str,
    pub attach: &'static str,
}

pub const LEGACY_ARM: ArmBones =
    ArmBones { elbow: "Bip01 L Forearm", wrist: "Bip01 L Hand", thumb: "Bip01 L Thumb1", attach: "Bip01 L ForeTwist" };
pub const FO4_ARM: ArmBones = ArmBones { elbow: "LArm_ForeArm1", wrist: "LArm_Hand", thumb: "LArm_Finger11", attach: FO4_ATTACH_BONE };

#[derive(Debug, Default)]
pub struct PipboyFit {
    pub reanchor: Option<Transform>,
    /// Degrees the skeleton mapping was turned about the FO4 forearm to face the screen like vanilla's.
    pub roll_degrees: f64,
    pub screen_wired: bool,
    pub screen_material: String,
    pub uv_swapped: bool,
    pub uv_flipped: [bool; 2],
    pub glove_shapes: usize,
    /// First person only: the move and scale that put the screen where vanilla's is.
    pub screen_fill: Option<Transform>,
    /// Third person only: the shift and scale that clear the FO4 forearms, and the least gap before and after it.
    pub arm_fit: Option<Transform>,
    pub arm_clearance: Option<[f64; 2]>,
}

fn name_of(nif: &NifFile, id: usize) -> Option<&str> {
    match nif.blocks[id].get_field("Name") {
        Some(NifValue::String(name)) => Some(name.trim_end_matches('\0')),
        _ => None,
    }
}

fn find_named(nif: &NifFile, name: &str) -> Option<usize> {
    (0..nif.blocks.len()).find(|&id| name_of(nif, id).is_some_and(|n| n.eq_ignore_ascii_case(name)))
}

fn find_geometry_prefixed(nif: &NifFile, prefix: &str) -> Option<usize> {
    (0..nif.blocks.len()).find(|&id| {
        nif.blocks[id].get_field("Vertex Data").is_some() && name_of(nif, id).is_some_and(|n| n.to_ascii_lowercase().starts_with(prefix))
    })
}

#[derive(Clone, Debug)]
pub struct VanillaScreen {
    pub frame: ScreenFrame,
    pub material: String,
    /// Vanilla's screen shader (its refs left out) and textures. A legacy shader under vanilla's material name
    /// still draws its own static screen picture, never the menu.
    pub shader: indexmap::IndexMap<String, NifValue>,
    pub textures: Option<NifValue>,
}

pub fn vanilla_screen(nif: &NifFile) -> Option<VanillaScreen> {
    let id = find_named(nif, SCREEN_SHAPE)?;
    let shader = nif.ref_index(id, "Shader Property")?;
    let material = match nif.blocks[shader].get_field("Name") {
        Some(NifValue::String(name)) if !name.trim_end_matches('\0').is_empty() => name.trim_end_matches('\0').to_string(),
        _ => return None,
    };
    let mut fields = nif.blocks[shader].fields.clone();
    for reference in ["Texture Set", "Controller", "Num Extra Data List", "Extra Data List"] {
        fields.shift_remove(reference);
    }
    let textures = nif.ref_index(shader, "Texture Set").and_then(|set| nif.blocks[set].get_field("Textures")).cloned();
    Some(VanillaScreen { frame: screen_frame_of(nif, id)?, material, shader: fields, textures })
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn scaled(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn norm(a: [f64; 3]) -> f64 {
    dot(a, a).sqrt()
}
fn unit(a: [f64; 3]) -> Option<[f64; 3]> {
    let n = norm(a);
    (n > 1e-9).then(|| scaled(a, 1.0 / n))
}

pub fn inverse(t: &Transform) -> Transform {
    let mut rotation = [[0.0; 3]; 3];
    for (i, row) in rotation.iter_mut().enumerate() {
        for (j, cell) in row.iter_mut().enumerate() {
            *cell = t.rotation[j][i];
        }
    }
    let scale = 1.0 / t.scale;
    let back = Transform { rotation, translation: [0.0; 3], scale };
    let moved = back.apply(t.translation);
    Transform { rotation, translation: scaled(moved, -1.0), scale }
}

struct ArmFrame {
    elbow: [f64; 3],
    axes: [[f64; 3]; 3],
    length: f64,
}

fn arm_frame(skeleton: &NifFile, bones: &ArmBones) -> Result<(ArmFrame, Transform), String> {
    let world = |name: &str| {
        find_named(skeleton, name).map(|id| skeleton.world_transform(id)).ok_or_else(|| format!("skeleton has no {name}"))
    };
    let (elbow, wrist, thumb, attach) = (world(bones.elbow)?, world(bones.wrist)?, world(bones.thumb)?, world(bones.attach)?);
    let along = sub(wrist.translation, elbow.translation);
    let x = unit(along).ok_or("forearm has no length")?;
    let thumb_dir = sub(thumb.translation, wrist.translation);
    let y = unit(sub(thumb_dir, scaled(x, dot(thumb_dir, x)))).ok_or("thumb lies on the forearm axis")?;
    let z = cross(x, y);
    Ok((ArmFrame { elbow: elbow.translation, axes: [x, y, z], length: norm(along) }, attach))
}

/// The rotation taking orthonormal axes `from` onto `to`: R₄·R₁ᵀ with the axes as columns, Σₖ to[k] ⊗ from[k].
fn rotation_onto(from: &[[f64; 3]; 3], to: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut rotation = [[0.0; 3]; 3];
    for k in 0..3 {
        for (i, row) in rotation.iter_mut().enumerate() {
            for (j, cell) in row.iter_mut().enumerate() {
                *cell += to[k][i] * from[k][j];
            }
        }
    }
    rotation
}

fn screen_axes(frame: &ScreenFrame) -> Option<[[f64; 3]; 3]> {
    let across = unit(frame.du)?;
    Some([across, frame.normal, cross(frame.normal, across)])
}

pub fn reanchor(source_skeleton: &NifFile, target_skeleton: &NifFile, source: &ArmBones, target: &ArmBones) -> Result<Transform, String> {
    let (from, from_attach) = arm_frame(source_skeleton, source)?;
    let (to, to_attach) = arm_frame(target_skeleton, target)?;
    let rotation = rotation_onto(&from.axes, &to.axes);
    let scale = to.length / from.length;
    let linear = Transform { rotation, translation: [0.0; 3], scale };
    let map = Transform { rotation, translation: sub(to.elbow, linear.apply(from.elbow)), scale };
    Ok(inverse(&to_attach).compose(&map).compose(&from_attach))
}

/// The target forearm line in its attach bone's space: (a point on it, its unit direction).
pub fn forearm_axis(target_skeleton: &NifFile, target: &ArmBones) -> Result<([f64; 3], [f64; 3]), String> {
    let (frame, attach) = arm_frame(target_skeleton, target)?;
    let back = inverse(&attach);
    let direction = Transform { rotation: back.rotation, translation: [0.0; 3], scale: 1.0 }.apply(frame.axes[0]);
    Ok((back.apply(frame.elbow), unit(direction).ok_or("degenerate forearm")?))
}

fn turn_about(point: [f64; 3], axis: [f64; 3], angle: f64) -> Transform {
    let (s, c) = angle.sin_cos();
    let t = 1.0 - c;
    let k = axis;
    let rotation = [
        [c + k[0] * k[0] * t, k[0] * k[1] * t - k[2] * s, k[0] * k[2] * t + k[1] * s],
        [k[1] * k[0] * t + k[2] * s, c + k[1] * k[1] * t, k[1] * k[2] * t - k[0] * s],
        [k[2] * k[0] * t - k[1] * s, k[2] * k[1] * t + k[0] * s, c + k[2] * k[2] * t],
    ];
    let linear = Transform { rotation, translation: [0.0; 3], scale: 1.0 };
    Transform { rotation, translation: sub(point, linear.apply(point)), scale: 1.0 }
}

/// Signed angle about `axis` taking `from` onto `to`, both projected onto the plane normal to `axis`.
fn roll_between(from: [f64; 3], to: [f64; 3], axis: [f64; 3]) -> f64 {
    let flat = |v: [f64; 3]| sub(v, scaled(axis, dot(v, axis)));
    let (a, b) = (flat(from), flat(to));
    dot(axis, cross(a, b)).atan2(dot(a, b))
}

fn write_transform(nif: &mut NifFile, id: usize, t: &Transform) {
    let r = &t.rotation;
    let m: BindMatrix = [
        [r[0][0], r[0][1], r[0][2], t.translation[0]],
        [r[1][0], r[1][1], r[1][2], t.translation[1]],
        [r[2][0], r[2][1], r[2][2], t.translation[2]],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let block = &mut nif.blocks[id];
    set_local(block, &m);
    block.set_field("Scale", NifValue::Float(t.scale));
}

fn root_children(nif: &NifFile) -> Vec<usize> {
    let kids = crate::operations::access::ref_list(nif.blocks.first().and_then(|root| root.get_field("Children")));
    kids.into_iter().filter(|&r| r >= 0 && (r as usize) < nif.blocks.len()).map(|r| r as usize).collect()
}

pub fn reanchor_to_pipboy_bone(nif: &mut NifFile, t: &Transform) {
    for child in root_children(nif) {
        let local = Transform::from_block(&nif.blocks[child]);
        write_transform(nif, child, &t.compose(&local));
    }
    for block in &mut nif.blocks {
        if block.type_name == "NiStringExtraData"
            && matches!(block.get_field("Name"), Some(NifValue::String(name)) if name.trim_end_matches('\0') == "Prn")
        {
            block.set_field("String Data", NifValue::String(FO4_ATTACH_BONE.into()));
        }
    }
}

/// A screen surface in root space: least-squares `p ≈ centre + du·(u − ū) + dv·(v − v̄)`.
#[derive(Clone, Copy, Debug)]
pub struct ScreenFrame {
    pub centre: [f64; 3],
    pub normal: [f64; 3],
    pub du: [f64; 3],
    pub dv: [f64; 3],
    pub uv_min: [f64; 2],
    pub uv_max: [f64; 2],
}

fn uvs(nif: &NifFile, id: usize) -> Vec<[f64; 2]> {
    let Some(NifValue::Array(vertices)) = nif.blocks[id].get_field("Vertex Data") else { return Vec::new() };
    let number = |value: Option<&NifValue>| match value {
        Some(NifValue::Float(v)) => *v,
        Some(NifValue::Int(v)) => *v as f64,
        Some(NifValue::UInt(v)) => *v as f64,
        _ => 0.0,
    };
    vertices
        .iter()
        .map(|vertex| match vertex {
            NifValue::Struct(f) => match f.get("UV") {
                Some(NifValue::Struct(uv)) => [number(uv.get("u")), number(uv.get("v"))],
                _ => [0.0; 2],
            },
            _ => [0.0; 2],
        })
        .collect()
}

pub fn screen_frame(nif: &NifFile, shape: &str) -> Option<ScreenFrame> {
    screen_frame_of(nif, find_named(nif, shape)?)
}

fn screen_frame_of(nif: &NifFile, id: usize) -> Option<ScreenFrame> {
    let to_root = inverse(&Transform::from_block(&nif.blocks[0])).compose(&nif.world_transform(id));
    let points: Vec<[f64; 3]> =
        vertex_positions(&nif.blocks[id])?.iter().map(|p| to_root.apply([p[0] as f64, p[1] as f64, p[2] as f64])).collect();
    let uv = uvs(nif, id);
    if points.len() < 3 || uv.len() != points.len() {
        return None;
    }
    let n = points.len() as f64;
    let mean3 = (0..3).map(|k| points.iter().map(|p| p[k]).sum::<f64>() / n).collect::<Vec<_>>();
    let centre = [mean3[0], mean3[1], mean3[2]];
    let (mu, mv) = (uv.iter().map(|t| t[0]).sum::<f64>() / n, uv.iter().map(|t| t[1]).sum::<f64>() / n);
    let (mut suu, mut suv, mut svv) = (0.0, 0.0, 0.0);
    let (mut spu, mut spv) = ([0.0; 3], [0.0; 3]);
    for (p, t) in points.iter().zip(&uv) {
        let (du, dv, dp) = (t[0] - mu, t[1] - mv, sub(*p, centre));
        suu += du * du;
        suv += du * dv;
        svv += dv * dv;
        for k in 0..3 {
            spu[k] += dp[k] * du;
            spv[k] += dp[k] * dv;
        }
    }
    let det = suu * svv - suv * suv;
    if det.abs() < 1e-12 {
        return None;
    }
    let du = [0, 1, 2].map(|k| (spu[k] * svv - spv[k] * suv) / det);
    let dv = [0, 1, 2].map(|k| (spv[k] * suu - spu[k] * suv) / det);
    let normal = unit(cross(du, dv))?;
    let fold = |pick: fn(f64, f64) -> f64, start: f64, k: usize| uv.iter().map(|t| t[k]).fold(start, pick);
    Some(ScreenFrame {
        centre,
        normal,
        du,
        dv,
        uv_min: [fold(f64::min, f64::MAX, 0), fold(f64::min, f64::MAX, 1)],
        uv_max: [fold(f64::max, f64::MIN, 0), fold(f64::max, f64::MIN, 1)],
    })
}

fn cosine(a: [f64; 3], b: [f64; 3]) -> f64 {
    dot(a, b) / (norm(a) * norm(b)).max(1e-12)
}

/// Copies `vanilla`'s screen glow over `nif`'s `Screen:0`, moved as vanilla's screen would be moved onto ours. Its shaders
/// lose their fade controllers: only vanilla's Pip-Boy device graph plays them.
pub fn copy_screen_glow(nif: &mut NifFile, vanilla: &NifFile) -> Result<(), String> {
    let glow = find_named(vanilla, SCREEN_GLOW).ok_or("the Fallout 4 Pip-Boy has no ScreenGlowEffect01")?;
    let theirs = screen_frame(vanilla, SCREEN_SHAPE).ok_or("the Fallout 4 Screen:0 has no usable UVs")?;
    let ours = screen_frame(nif, SCREEN_SHAPE).ok_or("Screen:0 has no usable UVs")?;
    let axes = |frame| screen_axes(frame).ok_or("a Screen:0 has no width");
    let rotation = rotation_onto(&axes(&theirs)?, &axes(&ours)?);
    let scale = (norm(ours.du) / norm(theirs.du).max(1e-9) + norm(ours.dv) / norm(theirs.dv).max(1e-9)) / 2.0;
    let linear = Transform { rotation, translation: [0.0; 3], scale };
    let onto_ours = Transform { rotation, translation: sub(ours.centre, linear.apply(theirs.centre)), scale };
    let placed = onto_ours.compose(&inverse(&Transform::from_block(&vanilla.blocks[0])).compose(&vanilla.world_transform(glow)));
    let mut source = vanilla.clone();
    for id in collect_dependency_tree(vanilla, &[glow]) {
        if source.blocks[id].type_name.ends_with("ShaderProperty") {
            source.blocks[id].set_field("Controller", NifValue::Ref(-1));
        }
    }
    let copied = copy_blocks(&source, &[glow], nif, Some(0))[&glow];
    write_transform(nif, copied, &placed);
    Ok(())
}

pub fn wire_screen(nif: &mut NifFile, vanilla: &VanillaScreen, fit: &mut PipboyFit) -> Result<(), String> {
    let lit = find_geometry_prefixed(nif, LEGACY_LIT_SCREEN).ok_or("no ScreenLit shape")?;
    {
        let material = vanilla.material.clone();
        let vanilla = &vanilla.frame;
        let ours = screen_frame_of(nif, lit).ok_or("ScreenLit has no usable UVs")?;
        let swap = cosine(ours.du, vanilla.dv).abs() > cosine(ours.du, vanilla.du).abs();
        let (du, dv) = if swap { (ours.dv, ours.du) } else { (ours.du, ours.dv) };
        let flip = [cosine(du, vanilla.du) < 0.0, cosine(dv, vanilla.dv) < 0.0];
        let (lo, hi) = if swap { ([ours.uv_min[1], ours.uv_min[0]], [ours.uv_max[1], ours.uv_max[0]]) } else { (ours.uv_min, ours.uv_max) };
        if let Some(NifValue::Array(vertices)) = nif.blocks[lit].get_field_mut("Vertex Data") {
            for vertex in vertices {
                let NifValue::Struct(f) = vertex else { continue };
                let Some(NifValue::Struct(uv)) = f.get_mut("UV") else { continue };
                let get = |key: &str| match uv.get(key) {
                    Some(NifValue::Float(v)) => *v,
                    _ => 0.0,
                };
                let raw = if swap { [get("v"), get("u")] } else { [get("u"), get("v")] };
                let mut out = [0.0; 2];
                for k in 0..2 {
                    let t = (raw[k] - lo[k]) / (hi[k] - lo[k]).max(1e-9);
                    let t = if flip[k] { 1.0 - t } else { t };
                    out[k] = vanilla.uv_min[k] + t * (vanilla.uv_max[k] - vanilla.uv_min[k]);
                }
                uv.insert("u".into(), NifValue::Float(out[0]));
                uv.insert("v".into(), NifValue::Float(out[1]));
            }
        }
        fit.uv_swapped = swap;
        fit.uv_flipped = flip;
        fit.screen_material = material;
    }
    nif.blocks[lit].set_field("Name", NifValue::String(SCREEN_SHAPE.into()));
    let shader = nif.ref_index(lit, "Shader Property").ok_or("Screen:0 has no shader property")?;
    if nif.blocks[shader].type_name != "BSLightingShaderProperty" {
        return Err(format!("Screen:0 shader is {}, not BSLightingShaderProperty", nif.blocks[shader].type_name));
    }
    for (field, value) in &vanilla.shader {
        nif.blocks[shader].set_field(field, value.clone());
    }
    if let (Some(textures), Some(set)) = (&vanilla.textures, nif.ref_index(shader, "Texture Set")) {
        nif.blocks[set].set_field("Textures", textures.clone());
    }
    fit.screen_wired = true;
    // Removed, not culled: the unlit copy draws the static picture over Screen:0 wherever anything shows it.
    let covers: Vec<usize> = [LEGACY_UNLIT_SCREEN]
        .into_iter()
        .chain(LEGACY_SCREEN_OVERLAYS)
        .chain(LEGACY_BUTTON_GLOWS)
        .filter_map(|prefix| find_geometry_prefixed(nif, prefix))
        .collect();
    nif.remove_blocks(&covers);
    Ok(())
}

/// Skinned shapes bind to the actor skeleton by bone name, whatever node they hang under.
pub fn merge_glove(nif: &mut NifFile, glove: &NifFile) -> usize {
    let shapes: Vec<usize> = (0..glove.blocks.len())
        .filter(|&id| glove.blocks[id].type_name == "BSTriShape" || glove.blocks[id].type_name == "BSSubIndexTriShape")
        .collect();
    if shapes.is_empty() {
        return 0;
    }
    crate::operations::copy::copy_blocks(glove, &shapes, nif, Some(0));
    shapes.len()
}

/// How far the 3rd-person model's outer surface stands off the FO4 forearm: a converted outfit's tight
/// Pip-Boy sleeve sits 0.25 over the body.
pub const ARM_GAP: f64 = 0.5;
const ALONG_STEP: f64 = 0.25;
const ANGLES: usize = 180;
const SHIFT_STEP: f64 = 0.05;
const SHIFT_STEPS: i32 = 30;
const SCALE_STEP: f64 = 0.005;
/// A model that would need more is broken input, not a thicker arm (the FO3 and FNV ones need 1.13).
const MAX_ARM_SCALE: f64 = 1.5;

/// The FO4 bodies' left forearm and hand vertices, posed on `skeleton`, in `PipboyBone` space.
pub fn forearm_points(bodies: &[&NifFile], skeleton: &NifFile) -> Result<Vec<[f64; 3]>, String> {
    let attach = find_named(skeleton, FO4_ATTACH_BONE).ok_or("skeleton has no PipboyBone")?;
    let back = inverse(&skeleton.world_transform(attach));
    let forearm = |bone: &str| bone.starts_with("larm_forearm") || bone == "larm_hand";
    Ok(bodies
        .iter()
        .flat_map(|body| crate::skin_retarget::posed_body_core_weights(body, skeleton))
        .filter(|(_, weights)| weights.iter().filter(|(bone, _)| forearm(bone)).map(|(_, w)| w).sum::<f64>() >= 0.5)
        .map(|(p, _)| back.apply(p))
        .collect())
}

fn add3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

/// Distance along `dir` from `origin` to triangle `t` (Möller–Trumbore), ahead of the origin only.
fn ray_hit(origin: [f64; 3], dir: [f64; 3], t: &[[f64; 3]; 3]) -> Option<f64> {
    let (e1, e2) = (sub(t[1], t[0]), sub(t[2], t[0]));
    let p = cross(dir, e2);
    let det = dot(e1, p);
    if det.abs() < 1e-12 {
        return None;
    }
    let s = sub(origin, t[0]);
    let (u, q) = (dot(s, p) / det, cross(s, e1));
    let (v, distance) = (dot(dir, q) / det, dot(e2, q) / det);
    (u >= 0.0 && v >= 0.0 && u + v <= 1.0 && distance > 1e-6).then_some(distance)
}

/// The model's outermost surface about the forearm line, per (along, angle): the arm shows wherever it reaches past
/// it. Geometry deeper in (FO4's band lining, FO3's inner rings) sits inside the arm by design and is ignored.
struct OuterShell {
    origin: [f64; 3],
    axis: [f64; 3],
    across: [f64; 3],
    up: [f64; 3],
    start: f64,
    radius: Vec<[Option<f64>; ANGLES]>,
}

impl OuterShell {
    fn new(nif: &NifFile, (origin, axis): ([f64; 3], [f64; 3])) -> Option<Self> {
        let root = inverse(&Transform::from_block(&nif.blocks[0]));
        let mut tris = Vec::new();
        for id in 0..nif.blocks.len() {
            let (Some(points), Some(indices)) = (vertex_positions(&nif.blocks[id]), triangle_indices(&nif.blocks[id])) else { continue };
            let to_root = root.compose(&nif.world_transform(id));
            let points: Vec<[f64; 3]> = points.iter().map(|p| to_root.apply(p.map(f64::from))).collect();
            tris.extend(indices.iter().filter_map(|t| Some([*points.get(t[0] as usize)?, *points.get(t[1] as usize)?, *points.get(t[2] as usize)?])));
        }
        let along = |p: [f64; 3]| dot(sub(p, origin), axis);
        let (start, end) = tris.iter().flatten().fold((f64::MAX, f64::MIN), |(lo, hi), &p| (lo.min(along(p)), hi.max(along(p))));
        let side = if axis[2].abs() < 0.9 { [0.0, 0.0, 1.0] } else { [1.0, 0.0, 0.0] };
        let across = unit(cross(axis, side))?;
        let up = cross(axis, across);
        let radius = (0..=((end - start) / ALONG_STEP).ceil() as usize)
            .map(|bin| {
                let at = start + bin as f64 * ALONG_STEP;
                let near: Vec<&[[f64; 3]; 3]> = tris
                    .iter()
                    .filter(|t| t.iter().map(|&p| along(p)).fold(f64::MAX, f64::min) <= at && t.iter().map(|&p| along(p)).fold(f64::MIN, f64::max) >= at)
                    .collect();
                let centre = add3(origin, scaled(axis, at));
                std::array::from_fn(|k| {
                    let angle = k as f64 * std::f64::consts::TAU / ANGLES as f64;
                    let dir = add3(scaled(across, angle.cos()), scaled(up, angle.sin()));
                    near.iter().filter_map(|t| ray_hit(centre, dir, t)).reduce(f64::max)
                })
            })
            .collect();
        Some(Self { origin, axis, across, up, start, radius })
    }

    fn outer_at(&self, p: [f64; 3]) -> Option<(f64, f64)> {
        let local = sub(p, self.origin);
        let along = dot(local, self.axis);
        let off = sub(local, scaled(self.axis, along));
        let angle = dot(off, self.up).atan2(dot(off, self.across)).rem_euclid(std::f64::consts::TAU);
        let bin = ((along - self.start) / ALONG_STEP).round();
        let k = (angle / std::f64::consts::TAU * ANGLES as f64).round() as usize % ANGLES;
        let outer = self.radius.get(usize::try_from(bin as i64).ok()?)?[k]?;
        Some((outer, norm(off)))
    }

    fn clearance(&self, arm: &[[f64; 3]], centre: [f64; 3], shift: [f64; 3], scale: f64) -> Option<f64> {
        arm.iter()
            .filter_map(|&p| {
                let (outer, radial) = self.outer_at(add3(centre, scaled(sub(sub(p, shift), centre), 1.0 / scale)))?;
                Some(scale * (outer - radial))
            })
            .reduce(f64::min)
    }
}

pub fn forearm_clearance(nif: &NifFile, arm: &[[f64; 3]], line: ([f64; 3], [f64; 3])) -> Option<f64> {
    OuterShell::new(nif, line)?.clearance(arm, line.0, [0.0; 3], 1.0)
}

/// The shift across the forearm, then the uniform scale about the model's elbow end, that stand its outer surface
/// [`ARM_GAP`] off every point of `arm` it covers: least scale first, then the shortest shift. The roll stays.
fn clear_forearm(nif: &NifFile, arm: &[[f64; 3]], line: ([f64; 3], [f64; 3])) -> Option<Transform> {
    let shell = OuterShell::new(nif, line)?;
    // Scaled about its middle, the band's elbow end creeps over the thicker upper forearm and asks for more
    // scale still.
    let elbow_end = add3(shell.origin, scaled(shell.axis, shell.start));
    let needed_scale = |shift: [f64; 3]| {
        arm.iter()
            .filter_map(|&p| shell.outer_at(sub(p, shift)).map(|(outer, radial)| (radial + ARM_GAP) / outer))
            .fold(1.0, f64::max)
    };
    let (_, shift) = (-SHIFT_STEPS..=SHIFT_STEPS)
        .flat_map(|i| (-SHIFT_STEPS..=SHIFT_STEPS).map(move |j| add3(scaled(shell.across, i as f64 * SHIFT_STEP), scaled(shell.up, j as f64 * SHIFT_STEP))))
        .map(|shift| ((needed_scale(shift), norm(shift)), shift))
        .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))?;
    // The estimate scales across the arm only; the band also grows towards the wrist, over points it did not cover.
    let mut scale = needed_scale(shift);
    while scale < MAX_ARM_SCALE && shell.clearance(arm, elbow_end, shift, scale)? < ARM_GAP - 1e-9 {
        scale += SCALE_STEP;
    }
    Some(Transform { rotation: Transform::IDENTITY.rotation, translation: sub(add3(elbow_end, shift), scaled(elbow_end, scale)), scale })
}

pub fn fit_legacy_pipboy(
    nif: &mut NifFile,
    source_skeleton: &NifFile,
    target_skeleton: &NifFile,
    vanilla: &VanillaScreen,
    glove: Option<&NifFile>,
    first_person: bool,
    bodies: &[&NifFile],
) -> Result<PipboyFit, String> {
    let mut fit = PipboyFit::default();
    let mut t = reanchor(source_skeleton, target_skeleton, &LEGACY_ARM, &FO4_ARM)?;
    // The thumb fixes the forearm roll only as well as the two bind poses agree on pronation. The one free
    // parameter left is solved from where vanilla's screen faces on the same bone.
    if let Some(ours) = find_geometry_prefixed(nif, LEGACY_LIT_SCREEN).and_then(|id| screen_frame_of(nif, id)) {
        let (point, axis) = forearm_axis(target_skeleton, &FO4_ARM)?;
        let normal = Transform { rotation: t.rotation, translation: [0.0; 3], scale: 1.0 }.apply(ours.normal);
        let angle = roll_between(normal, vanilla.frame.normal, axis);
        t = turn_about(point, axis, angle).compose(&t);
        fit.roll_degrees = angle.to_degrees();
    }
    reanchor_to_pipboy_bone(nif, &t);
    fit.reanchor = Some(t);
    wire_screen(nif, vanilla, &mut fit)?;
    // The Pip-Boy menu camera frames vanilla's screen. Fitted to the forearm alone, the legacy screen sits lower, smaller and
    // a few degrees askew in that frame.
    if first_person {
        let ours = screen_frame(nif, SCREEN_SHAPE).ok_or("Screen:0 has no usable UVs")?;
        let target = &vanilla.frame;
        let scale = (norm(target.du) / norm(ours.du).max(1e-9) + norm(target.dv) / norm(ours.dv).max(1e-9)) / 2.0;
        let axes = |frame| screen_axes(frame).ok_or("Screen:0 has no width");
        let rotation = rotation_onto(&axes(&ours)?, &axes(target)?);
        let linear = Transform { rotation, translation: [0.0; 3], scale };
        let fill = Transform { rotation, translation: sub(target.centre, linear.apply(ours.centre)), scale };
        reanchor_to_pipboy_bone(nif, &fill);
        fit.screen_fill = Some(fill);
    } else if !bodies.is_empty() {
        // Fitted to the bone line alone, FO4's forearm stands up to 0.7 through the band.
        let arm = forearm_points(bodies, target_skeleton)?;
        let line = forearm_axis(target_skeleton, &FO4_ARM)?;
        let before = forearm_clearance(nif, &arm, line).ok_or("the 3rd-person model covers none of the forearm")?;
        let clear = clear_forearm(nif, &arm, line).ok_or("the 3rd-person model covers none of the forearm")?;
        reanchor_to_pipboy_bone(nif, &clear);
        fit.arm_clearance = Some([before, forearm_clearance(nif, &arm, line).unwrap_or(before)]);
        fit.arm_fit = Some(clear);
    }
    if let Some(glove) = glove {
        fit.glove_shapes = merge_glove(nif, glove);
    }
    Ok(fit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn extracted(var: &str) -> Option<PathBuf> {
        std::env::var_os(var).map(PathBuf::from).filter(|p| source_vfs::is_dir(&p))
    }

    #[test]
    fn reanchor_between_equal_arms_is_the_attach_offset() {
        let Some(fo4) = extracted("FO4_EXTRACTED_DIR") else { return };
        let skeleton = NifFile::load(fo4.join("meshes/actors/character/_1stperson/characterassets/skeleton.nif")).unwrap();
        let t = reanchor(&skeleton, &skeleton, &FO4_ARM, &FO4_ARM).unwrap();
        assert!((t.scale - 1.0).abs() < 1e-9);
        let p = t.apply([1.0, 2.0, 3.0]);
        for (a, b) in p.iter().zip([1.0, 2.0, 3.0]) {
            assert!((a - b).abs() < 1e-4, "{p:?} {t:?}");
        }
    }

    #[test]
    fn fnv_glove_merges_as_fo4_skinned_shapes() {
        let (Some(fnv), Some(fo4)) = (extracted("FONV_EXTRACTED_DIR"), extracted("FO4_EXTRACTED_DIR")) else { return };
        let maps = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../conversion/src/embedded/translation_maps");
        let temp = tempfile::tempdir().unwrap();
        let out = temp.path().join("glove.nif");
        let options = crate::convert_file::ConvertFileOptions {
            translation_maps_dir: Some(maps),
            target_skeleton: Some(fo4.join("meshes/actors/character/_1stperson/characterassets/skeleton.nif")),
            ..Default::default()
        };
        let report = crate::convert_file::convert_nif_file(&fnv.join("meshes/characters/_male/lefthandpipboyglove1st.nif"), &out, "fnv", "fo4", None, &options).unwrap();
        eprintln!("glove: skinned {} remapped {} dropped {}", report.shapes_skinned, report.bones_remapped, report.bones_dropped_unmapped);
        let glove = NifFile::load(out).unwrap();
        let shape = (0..glove.blocks.len()).find(|&id| glove.blocks[id].type_name.ends_with("TriShape")).unwrap();
        let bones = glove.skin_bone_names(shape);
        eprintln!("glove bones: {bones:?}");
        assert!(bones.iter().any(|b| b.eq_ignore_ascii_case("LArm_Hand")), "{bones:?}");
        let mut pipboy = NifFile::load(fo4.join("meshes/pipboy/characterassets/pipboy.nif")).unwrap();
        let before = pipboy.blocks.len();
        assert!(merge_glove(&mut pipboy, &glove) > 0);
        assert!(pipboy.blocks.len() > before);
    }

    /// Both screens in PipboyBone space; vanilla's is centred on the bone, normal along its Y axis.
    #[test]
    fn fitted_fnv_screen_lands_on_the_fo4_screen() {
        let (Some(fnv), Some(fo4)) = (extracted("FONV_EXTRACTED_DIR"), extracted("FO4_EXTRACTED_DIR")) else {
            eprintln!("FONV_EXTRACTED_DIR / FO4_EXTRACTED_DIR not set; skipped");
            return;
        };
        for (source_skeleton, target_skeleton, mesh, vanilla_mesh) in [
            ("meshes/characters/_1stperson/skeleton.nif", "meshes/actors/character/_1stperson/characterassets/skeleton.nif", "pipboyarm.nif", "pipboy.nif"),
            ("meshes/characters/_male/skeleton.nif", "meshes/actors/character/characterassets/skeleton.nif", "pipboyarmnpc.nif", "pipboylowplayer.nif"),
        ] {
            let vanilla_screen = vanilla_screen(&NifFile::load(fo4.join("meshes/pipboy/characterassets").join(vanilla_mesh)).unwrap()).unwrap();
            let vanilla = vanilla_screen.frame;
            let temp = tempfile::tempdir().unwrap();
            let out = temp.path().join(mesh);
            crate::convert_file::convert_nif_file(&fnv.join("meshes/pipboy3000").join(mesh), &out, "fnv", "fo4", None, &Default::default()).unwrap();
            let mut nif = NifFile::load(out.clone()).unwrap();
            let source = NifFile::load(fnv.join(source_skeleton)).unwrap();
            let target = NifFile::load(fo4.join(target_skeleton)).unwrap();
            let fit = fit_legacy_pipboy(&mut nif, &source, &target, &vanilla_screen, None, mesh == "pipboyarm.nif", &[]).unwrap_or_else(|error| panic!("{mesh}: {error}"));
            assert!(["pipboyscreen:", "glare:", "statsglow:"].iter().all(|cover| find_geometry_prefixed(&nif, cover).is_none()), "{mesh}: a legacy screen layer is left");
            let shader = nif.ref_index(find_named(&nif, SCREEN_SHAPE).unwrap(), "Shader Property").unwrap();
            assert_eq!(nif.blocks[shader].get_field("Shader Type"), vanilla_screen.shader.get("Shader Type"), "{mesh}");
            let set = nif.ref_index(shader, "Texture Set").unwrap();
            assert_eq!(nif.blocks[set].get_field("Textures"), vanilla_screen.textures.as_ref(), "{mesh}");
            nif.save(Some(out.clone())).unwrap();
            let ours = screen_frame(&NifFile::load(out).unwrap(), SCREEN_SHAPE).unwrap();
            let offset = norm(sub(ours.centre, vanilla.centre));
            let along = dot(sub(ours.centre, vanilla.centre), vanilla.normal);
            eprintln!("{mesh}: offset along vanilla normal {along:.2}, in plane {:.2}; vanilla normal {:?} ours {:?}; vanilla du {:?} dv {:?}", (offset * offset - along * along).max(0.0).sqrt(), vanilla.normal, ours.normal, vanilla.du, vanilla.dv);
            let tilt = cosine(ours.normal, vanilla.normal).abs().min(1.0).acos().to_degrees();
            eprintln!(
                "{mesh}: roll {:.1} deg, scale {:.3}, screen centre {:?} vs vanilla {:?} (offset {offset:.2}), normal tilt {tilt:.1} deg, uv swap {} flip {:?}, du·du {:.2} dv·dv {:.2}",
                fit.roll_degrees, fit.reanchor.unwrap().scale, ours.centre, vanilla.centre, fit.uv_swapped, fit.uv_flipped,
                cosine(ours.du, vanilla.du), cosine(ours.dv, vanilla.dv)
            );
            assert!(cosine(ours.du, vanilla.du) > 0.7 && cosine(ours.dv, vanilla.dv) > 0.7, "{mesh}: UV axes disagree");
            let (limit, size, turn) = if mesh == "pipboyarm.nif" {
                (0.05, (norm(ours.du) / norm(vanilla.du) - 1.0).abs(), 0.5)
            } else {
                (3.0, 0.0, 10.0)
            };
            let across = cosine(ours.du, vanilla.du).min(1.0).acos().to_degrees();
            eprintln!("{mesh}: fill {:?}", fit.screen_fill);
            assert!(offset < limit, "{mesh}: screen centre {offset:.2} units from vanilla's");
            assert!(size < 0.1, "{mesh}: screen width off vanilla's by {size:.2}");
            assert!(tilt < turn && across < turn, "{mesh}: screen normal {tilt:.1} deg, width {across:.1} deg off vanilla's");
        }
    }

    #[test]
    fn fitted_third_person_band_clears_the_fo4_forearms() {
        let (Some(fo4), Some(fo3), Some(fnv)) = (extracted("FO4_EXTRACTED_DIR"), extracted("FO3_EXTRACTED_DIR"), extracted("FONV_EXTRACTED_DIR")) else {
            eprintln!("FO4_EXTRACTED_DIR / FO3_EXTRACTED_DIR / FONV_EXTRACTED_DIR not set; skipped");
            return;
        };
        let assets = fo4.join("meshes/actors/character/characterassets");
        let target = NifFile::load(assets.join("skeleton.nif")).unwrap();
        let [male, female] = ["malebody.nif", "femalebody.nif"].map(|body| NifFile::load(assets.join(body)).unwrap());
        let vanilla_nif = NifFile::load(fo4.join("meshes/pipboy/characterassets/pipboylowplayer.nif")).unwrap();
        let vanilla = vanilla_screen(&vanilla_nif).unwrap();
        let line = forearm_axis(&target, &FO4_ARM).unwrap();
        let arms = [("male", forearm_points(&[&male], &target).unwrap()), ("female", forearm_points(&[&female], &target).unwrap())];
        for (sex, arm) in &arms {
            eprintln!("vanilla over the {sex} forearm: least gap {:.2}", forearm_clearance(&vanilla_nif, arm, line).unwrap());
        }
        for (game, root) in [("fo3", fo3), ("fnv", fnv)] {
            let temp = tempfile::tempdir().unwrap();
            let out = temp.path().join("pipboyarmnpc.nif");
            crate::convert_file::convert_nif_file(&root.join("meshes/pipboy3000/pipboyarmnpc.nif"), &out, game, "fo4", None, &Default::default()).unwrap();
            let source = NifFile::load(root.join("meshes/characters/_male/skeleton.nif")).unwrap();
            let mut bone_line_only = NifFile::load(out.clone()).unwrap();
            fit_legacy_pipboy(&mut bone_line_only, &source, &target, &vanilla, None, false, &[]).unwrap();
            let mut nif = NifFile::load(out.clone()).unwrap();
            let fit = fit_legacy_pipboy(&mut nif, &source, &target, &vanilla, None, false, &[&male, &female]).unwrap();
            nif.save(Some(out.clone())).unwrap();
            let fitted = NifFile::load(out).unwrap();
            let scale = fit.arm_fit.unwrap().scale;
            eprintln!("{game}: arm fit scale {scale:.3}");
            for (sex, arm) in &arms {
                let (before, after) = (forearm_clearance(&bone_line_only, arm, line).unwrap(), forearm_clearance(&fitted, arm, line).unwrap());
                eprintln!("{game} over the {sex} forearm: least gap {before:.2} -> {after:.2}");
                assert!(after > ARM_GAP - 0.01, "{game}: the {sex} forearm stands {:.2} through the band", -after);
            }
            assert!(scale < 1.2, "{game}: scaled {scale:.3}");
            let screen = screen_frame(&fitted, SCREEN_SHAPE).unwrap();
            let tilt = cosine(screen.normal, vanilla.frame.normal).min(1.0).acos().to_degrees();
            assert!(tilt < 10.0, "{game}: screen normal {tilt:.1} deg off vanilla's");
        }
    }
}
